//! TLS to PostgreSQL for the gateway's own connections: which `sslmode` and CA file encrypt, and
//! which check the certificate. Most cases run against a fake server in the test, which answers
//! the `SSLRequest` as told and then refuses the login with a message that says whether it came
//! over TLS. One test runs against the PostgreSQL that `PGGATEWAY_TEST_PG` names, when it has
//! `ssl = on`.

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use common::{WAIT, self_signed, server_message};
use postgrejs_gateway_core::pg_tls::PgTls;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_postgres::NoTls;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;

/// The `SSLRequest` code.
const SSL_REQUEST: u32 = 80_877_103;

/// A server that takes one connection. It answers an `SSLRequest` with `S` and a TLS handshake
/// when it has a configuration, `N` when not, and refuses the login with "over TLS" or "in the
/// clear".
async fn fake_server(tls: Option<Arc<ServerConfig>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut tcp, _)) = listener.accept().await else {
            return;
        };
        let mut head = [0u8; 8];
        if tcp.read_exact(&mut head).await.is_err() {
            return;
        }
        if u32::from_be_bytes(head[4..8].try_into().unwrap()) != SSL_REQUEST {
            refuse(&mut tcp, &head, "in the clear").await;
            return;
        }
        match tls {
            Some(config) => {
                tcp.write_all(b"S").await.unwrap();
                let Ok(mut stream) = TlsAcceptor::from(config).accept(tcp).await else {
                    return;
                };
                let mut head = [0u8; 8];
                if stream.read_exact(&mut head).await.is_ok() {
                    refuse(&mut stream, &head, "over TLS").await;
                }
            }
            None => {
                tcp.write_all(b"N").await.unwrap();
                let mut head = [0u8; 8];
                if tcp.read_exact(&mut head).await.is_ok() {
                    refuse(&mut tcp, &head, "in the clear").await;
                }
            }
        }
    });
    port
}

/// Reads the rest of the `StartupMessage` whose first eight bytes are `head`, and refuses the
/// login with `how` in the message.
async fn refuse<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, head: &[u8; 8], how: &str) {
    let len = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
    let mut rest = vec![0u8; len.saturating_sub(8)];
    if stream.read_exact(&mut rest).await.is_err() {
        return;
    }
    let body = format!("SFATAL\0C28000\0Mrefused {how}\0\0");
    let _ = stream.write_all(&server_message(b'E', body.as_bytes())).await;
    let _ = stream.shutdown().await;
}

/// Connects to the fake server on `port` with `sslmode` and `ca_file`: `Ok` with the message
/// the server refused the login with, `Err` with why the connection failed before that.
async fn login(port: u16, sslmode: &str, ca_file: Option<&PathBuf>) -> Result<String, String> {
    let config: tokio_postgres::Config =
        format!("host=localhost hostaddr=127.0.0.1 port={port} user=alice sslmode={sslmode}")
            .parse()
            .unwrap();
    let tls = PgTls::new(&config, ca_file.map(PathBuf::as_path))?;
    let error = timeout(WAIT, config.connect(tls))
        .await
        .unwrap()
        .err()
        .expect("the fake server refuses every login");
    match error.as_db_error() {
        Some(db) => Ok(db.message().to_string()),
        None => Err(format!("{error:?}")),
    }
}

/// The PEM in `pem`, in a file of its own.
fn pem_file(name: &str, pem: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("postgrejs-gateway-pg-tls-{name}-{}.pem", std::process::id()));
    std::fs::write(&path, pem).unwrap();
    path
}

#[tokio::test]
async fn prefers_tls_and_takes_any_certificate_without_a_ca_file() {
    // A certificate for another name, which nothing trusts: libpq's prefer takes it as well.
    let certs = self_signed();
    let port = fake_server(Some(certs.server.clone())).await;
    assert_eq!(login(port, "prefer", None).await, Ok("refused over TLS".into()));

    let port = fake_server(None).await;
    assert_eq!(login(port, "prefer", None).await, Ok("refused in the clear".into()));
}

#[tokio::test]
async fn checks_the_certificate_under_require() {
    let certs = self_signed();
    let port = fake_server(Some(certs.server.clone())).await;
    let error = login(port, "require", None).await.unwrap_err();
    assert!(error.contains("InvalidCertificate(UnknownIssuer)"), "{error}");

    // The certificate is for 127.0.0.1, and the URL names localhost.
    let ca = pem_file("require", &certs.cert_pem);
    let port = fake_server(Some(certs.server.clone())).await;
    let error = login(port, "require", Some(&ca)).await.unwrap_err();
    assert!(error.contains("InvalidCertificate(NotValidForName"), "{error}");

    let named = common::self_signed_for("localhost");
    let ca = pem_file("named", &named.cert_pem);
    let port = fake_server(Some(named.server.clone())).await;
    assert_eq!(login(port, "require", Some(&ca)).await, Ok("refused over TLS".into()));

    let port = fake_server(None).await;
    let error = login(port, "require", Some(&ca)).await.unwrap_err();
    assert!(error.contains("server does not support TLS"), "{error}");
}

#[tokio::test]
async fn checks_the_certificate_whenever_a_ca_file_is_given() {
    let certs = common::self_signed_for("localhost");
    let other = common::self_signed_for("localhost");
    let ca = pem_file("other", &other.cert_pem);
    let port = fake_server(Some(certs.server.clone())).await;
    let error = login(port, "prefer", Some(&ca)).await.unwrap_err();
    assert!(error.contains("InvalidCertificate(BadSignature)"), "{error}");
}

#[tokio::test]
async fn sends_no_ssl_request_under_disable() {
    let certs = self_signed();
    let port = fake_server(Some(certs.server.clone())).await;
    assert_eq!(login(port, "disable", None).await, Ok("refused in the clear".into()));
}

#[cfg(unix)]
#[tokio::test]
async fn goes_without_tls_over_a_unix_socket() {
    // tokio-postgres names no host over a socket, and the server says N to the SSLRequest.
    let dir = std::env::temp_dir().join(format!("postgrejs-gateway-pg-tls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join(".s.PGSQL.5432");
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut head = [0u8; 8];
            if stream.read_exact(&mut head).await.is_err() {
                continue;
            }
            if u32::from_be_bytes(head[4..8].try_into().unwrap()) == SSL_REQUEST {
                stream.write_all(b"N").await.unwrap();
                if stream.read_exact(&mut head).await.is_err() {
                    continue;
                }
            }
            refuse(&mut stream, &head, "in the clear").await;
        }
    });
    for (sslmode, expected) in [
        ("prefer", Ok("refused in the clear".to_string())),
        ("require", Err("server does not support TLS")),
    ] {
        let config: tokio_postgres::Config = format!("host={} user=alice sslmode={sslmode}", dir.display())
            .parse()
            .unwrap();
        let tls = PgTls::new(&config, Some(&pem_file("socket", &self_signed().cert_pem))).unwrap();
        let error = timeout(WAIT, config.connect(tls)).await.unwrap().err().unwrap();
        match (error.as_db_error(), expected) {
            (Some(db), Ok(message)) => assert_eq!(db.message(), message, "sslmode={sslmode}"),
            (None, Err(text)) => assert!(format!("{error:?}").contains(text), "{error:?}"),
            (_, _) => panic!("sslmode={sslmode}: {error:?}"),
        }
    }
}

#[tokio::test]
async fn says_what_is_wrong_with_a_ca_file() {
    let config: tokio_postgres::Config = "host=localhost user=alice".parse().unwrap();
    let missing = PgTls::new(&config, Some("/nowhere.pem".as_ref())).unwrap_err();
    assert!(
        missing.starts_with("cannot read certificates from /nowhere.pem"),
        "{missing}"
    );
    let empty = pem_file("empty", "");
    let error = PgTls::new(&config, Some(&empty)).unwrap_err();
    assert!(error.ends_with("holds no certificate"), "{error}");
}

#[tokio::test]
async fn encrypts_to_a_real_server_by_default() {
    let Ok(server) = std::env::var("PGGATEWAY_TEST_PG") else {
        eprintln!("skipped: PGGATEWAY_TEST_PG is not set");
        return;
    };
    let url = |mode: &str| format!("postgres://postgres@{server}/postgres?sslmode={mode}");
    let (plain, connection) = tokio_postgres::connect(&url("disable"), NoTls).await.unwrap();
    tokio::spawn(connection);
    let ssl: String = plain.query_one("show ssl", &[]).await.unwrap().get(0);
    if ssl != "on" {
        eprintln!("skipped: the server has ssl = {ssl}");
        return;
    }
    for (mode, encrypted) in [("prefer", true), ("disable", false)] {
        let config: tokio_postgres::Config = url(mode).parse().unwrap();
        let (client, connection) = config.connect(PgTls::new(&config, None).unwrap()).await.unwrap();
        tokio::spawn(connection);
        let ssl: bool = client
            .query_one("select ssl from pg_stat_ssl where pid = pg_backend_pid()", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(ssl, encrypted, "sslmode={mode}");
    }
}
