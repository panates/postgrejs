//! A fake identity provider on plain HTTP on this machine: a discovery document and a key set the
//! test can change, a count of the key set's requests, and keys of each algorithm to sign tokens
//! with.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use bytes::Bytes;
use http_body_util::Full;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair, RSA_PKCS1_SHA256, RsaKeyPair,
    RsaPublicKeyComponents,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;

/// The RSA key the tests sign with, PKCS#8 in DER. ring cannot make RSA keys, so this one was made
/// for the tests with `openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048` and
/// `openssl pkcs8 -topk8 -nocrypt`, and guards nothing.
const TEST_ONLY_RSA: &[u8] = include_bytes!("../fixtures/oidc-test-only-rsa.pk8");

/// A key to sign tokens with, and its JWK.
pub enum Signer {
    Rsa(RsaKeyPair),
    P256(EcdsaKeyPair),
    Ed25519(Ed25519KeyPair),
}

impl Signer {
    pub fn rsa() -> Self {
        Signer::Rsa(RsaKeyPair::from_pkcs8(TEST_ONLY_RSA).unwrap())
    }

    pub fn p256() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        Signer::P256(EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap())
    }

    pub fn ed25519() -> Self {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Signer::Ed25519(Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap())
    }

    /// The algorithm a token signed with this key names.
    pub fn alg(&self) -> &'static str {
        match self {
            Signer::Rsa(_) => "RS256",
            Signer::P256(_) => "ES256",
            Signer::Ed25519(_) => "EdDSA",
        }
    }

    /// The public key as a JWK with id `kid`.
    pub fn jwk(&self, kid: &str) -> Value {
        match self {
            Signer::Rsa(k) => {
                let public = RsaPublicKeyComponents::<Vec<u8>>::from(k.public());
                json!({
                    "kty": "RSA", "kid": kid, "use": "sig",
                    "n": B64.encode(&public.n), "e": B64.encode(&public.e),
                })
            }
            Signer::P256(k) => {
                let point = k.public_key().as_ref();
                json!({
                    "kty": "EC", "crv": "P-256", "kid": kid,
                    "x": B64.encode(&point[1..33]), "y": B64.encode(&point[33..65]),
                })
            }
            Signer::Ed25519(k) => json!({
                "kty": "OKP", "crv": "Ed25519", "kid": kid,
                "x": B64.encode(k.public_key().as_ref()),
            }),
        }
    }

    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        let rng = SystemRandom::new();
        match self {
            Signer::Rsa(k) => {
                let mut signature = vec![0; k.public().modulus_len()];
                k.sign(&RSA_PKCS1_SHA256, &rng, message, &mut signature).unwrap();
                signature
            }
            Signer::P256(k) => k.sign(&rng, message).unwrap().as_ref().to_vec(),
            Signer::Ed25519(k) => k.sign(message).as_ref().to_vec(),
        }
    }

    /// A token with this header and these claims, signed with this key.
    pub fn token(&self, header: &Value, claims: &Value) -> String {
        let signed = format!("{}.{}", B64.encode(header.to_string()), B64.encode(claims.to_string()));
        let signature = self.sign(signed.as_bytes());
        format!("{signed}.{}", B64.encode(signature))
    }

    /// A token for `kid` with these claims, its header naming this key's algorithm.
    pub fn token_for(&self, kid: &str, claims: &Value) -> String {
        self.token(&json!({ "alg": self.alg(), "typ": "JWT", "kid": kid }), claims)
    }
}

/// The fake provider: its issuer and what it serves.
pub struct Idp {
    pub issuer: String,
    /// The key set served at `/jwks`.
    pub jwks: Arc<Mutex<Value>>,
    /// The issuer the discovery document names, the provider's own unless a test changes it.
    pub named_issuer: Arc<Mutex<String>>,
    /// How many times the key set has been asked for.
    pub key_requests: Arc<AtomicU64>,
}

impl Idp {
    /// A provider on a free port serving `jwks` over plain HTTP.
    pub async fn start(jwks: Value) -> Self {
        Self::serve(jwks, None).await
    }

    /// A provider on a free port serving `jwks` over HTTPS as `localhost`, with a certificate of
    /// its own. Returns the provider and the certificate as PEM, for the issuer's `ca_file`.
    pub async fn start_tls(jwks: Value) -> (Self, String) {
        let signed = super::self_signed_for("localhost");
        (Self::serve(jwks, Some(signed.server)).await, signed.cert_pem)
    }

    async fn serve(jwks: Value, tls: Option<Arc<ServerConfig>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let base = match tls {
            Some(_) => format!("https://localhost:{}", addr.port()),
            None => format!("http://{addr}"),
        };
        let issuer = format!("{base}/realms/shop");
        let acceptor = tls.map(TlsAcceptor::from);
        let idp = Idp {
            issuer: issuer.clone(),
            jwks: Arc::new(Mutex::new(jwks)),
            named_issuer: Arc::new(Mutex::new(issuer.clone())),
            key_requests: Arc::default(),
        };
        let (jwks, named, requests) = (idp.jwks.clone(), idp.named_issuer.clone(), idp.key_requests.clone());
        let jwks_uri = format!("{base}/jwks");
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (jwks, named, requests) = (jwks.clone(), named.clone(), requests.clone());
                let (jwks_uri, acceptor) = (jwks_uri.clone(), acceptor.clone());
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let body = match req.uri().path() {
                            "/realms/shop/.well-known/openid-configuration" => Some(json!({
                                "issuer": *named.lock().unwrap(),
                                "jwks_uri": jwks_uri,
                            })),
                            "/jwks" => {
                                requests.fetch_add(1, Ordering::SeqCst);
                                Some(jwks.lock().unwrap().clone())
                            }
                            _ => None,
                        };
                        let response = match body {
                            Some(body) => Response::new(Full::new(Bytes::from(body.to_string()))),
                            None => Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Full::new(Bytes::new()))
                                .unwrap(),
                        };
                        async move { Ok::<_, Infallible>(response) }
                    });
                    match acceptor {
                        Some(acceptor) => {
                            let Ok(stream) = acceptor.accept(stream).await else {
                                return;
                            };
                            let _ = http1::Builder::new()
                                .serve_connection(TokioIo::new(stream), service)
                                .await;
                        }
                        None => {
                            let _ = http1::Builder::new()
                                .serve_connection(TokioIo::new(stream), service)
                                .await;
                        }
                    }
                });
            }
        });
        idp
    }

    pub fn key_requests(&self) -> u64 {
        self.key_requests.load(Ordering::SeqCst)
    }
}
