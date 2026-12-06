//! TLS to PostgreSQL for the gateway's own connections: which `sslmode` and CA file encrypt, and
//! which check the certificate. Most cases run against a fake server in the test, which answers
//! the `SSLRequest` as told and then refuses the login with a message that says whether it came
//! over TLS. One test runs against the PostgreSQL that `PGGATEWAY_TEST_PG` names, when it has
//! `ssl = on`, and one binds SCRAM to that server's certificate when `PGGATEWAY_TEST_SCRAM_ROLE`
//! names a role `pg_hba.conf` asks a SCRAM password of over 127.0.0.1.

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

/// Reads one message of the extended kind (type byte, length, body) from `stream`.
async fn read_message<S: AsyncRead + Unpin>(stream: &mut S) -> std::io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; 5];
    stream.read_exact(&mut head).await?;
    let mut body = vec![0u8; (u32::from_be_bytes(head[1..].try_into().unwrap()) as usize).saturating_sub(4)];
    stream.read_exact(&mut body).await?;
    Ok((head[0], body))
}

/// A server that takes one TLS connection with `tls`, asks for SCRAM with channel binding, and
/// refuses the login with the mechanism the client chose and the `c=` its last message carried.
async fn scram_server(tls: Arc<ServerConfig>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // A client that gives up halfway ends the exchange early, which is no failure here.
    tokio::spawn(async move { scram_exchange(listener, tls).await.ok() });
    port
}

async fn scram_exchange(listener: TcpListener, tls: Arc<ServerConfig>) -> std::io::Result<()> {
    let (mut tcp, _) = listener.accept().await?;
    let mut head = [0u8; 8];
    tcp.read_exact(&mut head).await?;
    tcp.write_all(b"S").await?;
    let mut stream = TlsAcceptor::from(tls).accept(tcp).await?;
    stream.read_exact(&mut head).await?;
    let mut startup = vec![0u8; (u32::from_be_bytes(head[..4].try_into().unwrap()) as usize).saturating_sub(8)];
    stream.read_exact(&mut startup).await?;

    let mut sasl = 10u32.to_be_bytes().to_vec();
    sasl.extend_from_slice(b"SCRAM-SHA-256-PLUS\0SCRAM-SHA-256\0\0");
    stream.write_all(&server_message(b'R', &sasl)).await?;
    let (_, initial) = read_message(&mut stream).await?;
    let end = initial.iter().position(|b| *b == 0).unwrap();
    let mechanism = String::from_utf8_lossy(&initial[..end]).into_owned();
    let first = String::from_utf8_lossy(&initial[end + 5..]).into_owned();
    let nonce = first.split(",r=").nth(1).unwrap_or_default().to_string();

    let mut challenge = 11u32.to_be_bytes().to_vec();
    challenge.extend_from_slice(format!("r={nonce}server,s=c2FsdA==,i=4096").as_bytes());
    stream.write_all(&server_message(b'R', &challenge)).await?;
    let (_, last) = read_message(&mut stream).await?;
    let last = String::from_utf8_lossy(&last).into_owned();
    let binding = last.split(',').find_map(|f| f.strip_prefix("c=")).unwrap_or_default();
    let body = format!("SFATAL\0C28P01\0M{mechanism} {binding}\0\0");
    stream.write_all(&server_message(b'E', body.as_bytes())).await?;
    stream.shutdown().await
}

/// The message the SCRAM server refused a login on `port` with, connecting with `options`.
async fn scram_login(port: u16, options: &str, ca: &std::path::Path) -> Result<String, String> {
    let config: tokio_postgres::Config =
        format!("host=localhost hostaddr=127.0.0.1 port={port} user=alice password=secret {options}")
            .parse()
            .unwrap();
    let tls = PgTls::new(&config, Some(ca))?;
    let error = timeout(WAIT, config.connect(tls)).await.unwrap().err().unwrap();
    match error.as_db_error() {
        Some(db) => Ok(db.message().to_string()),
        None => Err(format!("{error:?}")),
    }
}

#[tokio::test]
async fn binds_scram_to_the_servers_certificate() {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    for (algorithm, hash) in [
        (&rcgen::PKCS_ECDSA_P256_SHA256, &ring::digest::SHA256),
        (&rcgen::PKCS_ECDSA_P384_SHA384, &ring::digest::SHA384),
    ] {
        let certified = certified_with(algorithm);
        let ca = pem_file("bound", &certified.cert.pem());
        let server = tls_server(&certified);
        let mut data = b"p=tls-server-end-point,,".to_vec();
        data.extend_from_slice(ring::digest::digest(hash, certified.cert.der()).as_ref());
        let expected = format!("SCRAM-SHA-256-PLUS {}", STANDARD.encode(data));
        let port = scram_server(server.clone()).await;
        assert_eq!(
            scram_login(port, "sslmode=require channel_binding=require", &ca).await,
            Ok(expected.clone())
        );
        // prefer, the default, binds as well when it can.
        let port = scram_server(server).await;
        assert_eq!(scram_login(port, "", &ca).await, Ok(expected));
    }

    // An Ed25519 certificate names no hash, so there is nothing to bind to, as for PostgreSQL.
    let unbound = certified_with(&rcgen::PKCS_ED25519);
    let ca = pem_file("ed25519", &unbound.cert.pem());
    let port = scram_server(tls_server(&unbound)).await;
    let error = scram_login(port, "channel_binding=require", &ca).await.unwrap_err();
    assert!(error.contains("server did not use channel binding"), "{error}");
    let port = scram_server(tls_server(&unbound)).await;
    // n: no binding. PostgreSQL takes it; y would be refused, as it offered SCRAM-SHA-256-PLUS.
    assert_eq!(
        scram_login(port, "", &ca).await,
        Ok(format!("SCRAM-SHA-256 {}", STANDARD.encode("n,,")))
    );
}

/// A self-signed certificate for localhost with a key for `algorithm`.
fn certified_with(algorithm: &'static rcgen::SignatureAlgorithm) -> rcgen::CertifiedKey<rcgen::KeyPair> {
    let signing_key = rcgen::KeyPair::generate_for(algorithm).unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .self_signed(&signing_key)
        .unwrap();
    rcgen::CertifiedKey { cert, signing_key }
}

/// A TLS server configuration for `certified`.
fn tls_server(certified: &rcgen::CertifiedKey<rcgen::KeyPair>) -> Arc<ServerConfig> {
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()));
    let config = ServerConfig::builder_with_provider(Arc::new(tokio_rustls::rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(certified.cert.der().to_vec())], key)
        .unwrap();
    Arc::new(config)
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

/// SCRAM-SHA-256-PLUS against a real server: `channel_binding=require` connects only if the
/// server's hash of its own certificate matches this one's, so a login that gets in shows both
/// agree. Set up by gateway/crates/extension/docker-test.sh and CI, on Debian's certificate.
#[tokio::test]
async fn binds_scram_to_a_real_servers_certificate() {
    let Ok(role) = std::env::var("PGGATEWAY_TEST_SCRAM_ROLE") else {
        eprintln!("skipped: PGGATEWAY_TEST_SCRAM_ROLE is not set");
        return;
    };
    let server = std::env::var("PGGATEWAY_TEST_PG").expect("PGGATEWAY_TEST_PG names the server");
    let (admin, connection) = tokio_postgres::connect(&format!("postgres://postgres@{server}/postgres"), NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    admin
        .batch_execute(&format!(
            "drop role if exists {role}; create role {role} login password 'secret'"
        ))
        .await
        .unwrap();

    let url = |password: &str| {
        format!("postgres://{role}:{password}@{server}/postgres?sslmode=prefer&channel_binding=require")
    };
    let config: tokio_postgres::Config = url("secret").parse().unwrap();
    let (client, connection) = config
        .connect(PgTls::new(&config, None).unwrap())
        .await
        .expect("SCRAM-SHA-256-PLUS with the server's own certificate hash");
    tokio::spawn(connection);
    let ssl: bool = client
        .query_one("select ssl from pg_stat_ssl where pid = pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    assert!(ssl);

    // The server does check the password: a wrong one is refused.
    let config: tokio_postgres::Config = url("wrong").parse().unwrap();
    let error = config.connect(PgTls::new(&config, None).unwrap()).await.err().unwrap();
    assert_eq!(
        error.code(),
        Some(&tokio_postgres::error::SqlState::INVALID_PASSWORD),
        "{error:?}"
    );
}
