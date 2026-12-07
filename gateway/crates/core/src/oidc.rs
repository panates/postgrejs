//! Access tokens from an identity provider: an OpenID Connect JWT, checked against the keys its
//! issuer publishes, whose role claim names the role to log in as (docs/decisions/gateway.md,
//! "Access tokens").
//!
//! Only the issuers in the configuration are ever asked for anything. A token's `iss` picks one
//! of them before any key is looked up, and the `jku`, `x5u` and `jwk` headers a token may carry
//! are never read: the keys come from the issuer's discovery document alone.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Request, StatusCode, Uri};
use hyper_util::rt::TokioIo;
use ring::signature::{
    ECDSA_P256_SHA256_FIXED, ED25519, RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents, UnparsedPublicKey,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::event;

/// The longest role name PostgreSQL keeps whole: `NAMEDATALEN` less one. A longer one is cut short,
/// which would turn `shop_ro_and_more` into a name the patterns were never asked about.
pub const MAX_ROLE_LEN: usize = 63;

/// How far a token's `exp` and `nbf` may be off, for the clocks of the provider and the proxy.
pub const LEEWAY_SECS: f64 = 60.0;

/// The most of a discovery document or a key set that is read.
const MAX_BODY: usize = 1024 * 1024;

/// One `[[access.oidc]]` block: an issuer whose tokens log in, and what they may log in as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuerSettings {
    /// The issuer, exactly as its tokens' `iss` reads.
    pub issuer: String,
    /// What a token's `aud` must hold.
    pub audience: String,
    /// The claim that names the role, `sub` by default.
    pub role_claim: String,
    /// The roles a token may name: exact names and `*` patterns.
    pub roles: Vec<String>,
    /// The databases it may log in to, `None` for every one.
    pub databases: Option<Vec<String>>,
    /// A PEM file of the certificates to check the issuer's against, in place of the system's.
    pub ca_file: Option<PathBuf>,
}

/// How often the keys are fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// How often the keys are fetched again while all is well.
    pub refresh: Duration,
    /// The least time between two fetches from one issuer, whatever asks for them: a token with
    /// a `kid` nobody knows, or a provider that is down.
    pub min_gap: Duration,
    /// How long one request may take.
    pub timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            refresh: Duration::from_secs(3600),
            min_gap: Duration::from_secs(60),
            timeout: Duration::from_secs(10),
        }
    }
}

/// What a token admits: the role and the database of the login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admitted {
    pub role: String,
    pub database: String,
}

/// A public key from an issuer's key set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Jwk {
    /// `kty` `RSA`: the modulus and exponent, big-endian.
    Rsa { n: Vec<u8>, e: Vec<u8> },
    /// `kty` `EC` on `P-256`: the uncompressed point.
    P256(Vec<u8>),
    /// `kty` `OKP` on `Ed25519`: the public key.
    Ed25519(Vec<u8>),
}

/// A key and the algorithm its JWK names, if it names one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub kid: Option<String>,
    pub alg: Option<String>,
    pub jwk: Jwk,
}

/// The issuers of a proxy, each with the keys it has fetched.
#[derive(Debug)]
pub struct Oidc {
    providers: Vec<Arc<Provider>>,
}

impl Oidc {
    /// The issuers in `settings`, each fetching its keys in the background from now on: at once,
    /// then every `timing.refresh`, and every `timing.min_gap` while it has none. A provider that
    /// cannot be reached is logged, and its tokens are refused until its keys arrive.
    ///
    /// # Errors
    ///
    /// When a `ca_file` cannot be read, or no certificates can be found to check an issuer's
    /// against.
    pub fn start(settings: Vec<IssuerSettings>, timing: Timing) -> Result<Arc<Self>, String> {
        let mut providers = Vec::new();
        for settings in settings {
            let tls = client_config(&settings)?;
            let provider = Arc::new(Provider {
                settings,
                timing,
                tls,
                keys: RwLock::new(Vec::new()),
                last_fetch: tokio::sync::Mutex::new(None),
                fetches: Default::default(),
            });
            spawn_refresh(Arc::downgrade(&provider));
            providers.push(provider);
        }
        Ok(Arc::new(Oidc { providers }))
    }

    /// Checks `token` and returns the role and database it logs in to: the one `database` names,
    /// or the role's own when it is empty.
    ///
    /// # Errors
    ///
    /// Why the token gets no login, for the log. It never holds the token.
    pub async fn check(&self, token: &str, database: &str) -> Result<Admitted, String> {
        let parsed = Parsed::new(token)?;
        let iss = parsed.payload["iss"].as_str().ok_or("the token has no iss")?;
        let provider = self
            .providers
            .iter()
            .find(|p| p.settings.issuer == iss)
            .ok_or_else(|| format!("issuer {} is not configured", shorten(iss)))?;
        let key = provider.key(parsed.kid()).await?;
        check(
            &parsed,
            &key,
            &provider.settings,
            database,
            crate::token::unix_now() as f64,
        )
    }

    /// How many times each issuer's keys have been asked for, by issuer, for the tests.
    pub fn fetches(&self) -> HashMap<String, u64> {
        self.providers
            .iter()
            .map(|p| {
                let n = p.fetches.load(std::sync::atomic::Ordering::Relaxed);
                (p.settings.issuer.clone(), n)
            })
            .collect()
    }
}

/// Checks `token` against `key`, alone: signature, claims, role and database. [`Oidc::check`]
/// finds the key; this is the rest.
///
/// # Errors
///
/// Why the token gets no login.
pub fn verify(token: &str, key: &Key, settings: &IssuerSettings, database: &str, now: f64) -> Result<Admitted, String> {
    check(&Parsed::new(token)?, key, settings, database, now)
}

/// Reads a JWKS document: every key of a type and curve this proxy checks, and not for `enc`.
/// Keys of other types are passed over.
///
/// # Errors
///
/// When it has no `keys` array, or a key it would keep is malformed.
pub fn parse_jwks(doc: &Value) -> Result<Vec<Key>, String> {
    let keys = doc["keys"].as_array().ok_or("the key set has no keys array")?;
    let mut out = Vec::new();
    for key in keys {
        if key["use"].as_str() == Some("enc") {
            continue;
        }
        let field = |name: &str| -> Result<Vec<u8>, String> {
            let text = key[name].as_str().ok_or_else(|| format!("a key without {name}"))?;
            B64.decode(text)
                .map_err(|_| format!("a key whose {name} is not base64url"))
        };
        let jwk = match (key["kty"].as_str(), key["crv"].as_str()) {
            (Some("RSA"), _) => Jwk::Rsa {
                n: field("n")?,
                e: field("e")?,
            },
            (Some("EC"), Some("P-256")) => {
                let (x, y) = (field("x")?, field("y")?);
                if x.len() != 32 || y.len() != 32 {
                    return Err("a P-256 key whose x or y is not 32 bytes".into());
                }
                Jwk::P256([&[4u8][..], &x, &y].concat())
            }
            (Some("OKP"), Some("Ed25519")) => Jwk::Ed25519(field("x")?),
            _ => continue,
        };
        out.push(Key {
            kid: key["kid"].as_str().map(str::to_string),
            alg: key["alg"].as_str().map(str::to_string),
            jwk,
        });
    }
    Ok(out)
}

/// Whether `role` matches `pattern`, in which each `*` stands for any run of characters.
pub fn matches(pattern: &str, role: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == role;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if role.len() < first.len() + last.len() || !role.starts_with(first) || !role.ends_with(last) {
        return false;
    }
    let mut rest = &role[first.len()..role.len() - last.len()];
    let middle = &parts[1..parts.len() - 1];
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

/// Whether `url` may be fetched over plain HTTP: only on this machine, for the tests.
pub fn loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The issuer's discovery document's address: the issuer, a trailing `/` taken off, and
/// `/.well-known/openid-configuration`.
pub fn discovery_url(issuer: &str) -> String {
    format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'))
}

/// One issuer and its keys.
struct Provider {
    settings: IssuerSettings,
    timing: Timing,
    tls: Arc<ClientConfig>,
    keys: RwLock<Vec<Key>>,
    /// When the keys were last asked for, whatever came of it. Held while a fetch is under way,
    /// so that only one runs at a time.
    last_fetch: tokio::sync::Mutex<Option<Instant>>,
    fetches: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider")
            .field("issuer", &self.settings.issuer)
            .finish_non_exhaustive()
    }
}

impl Provider {
    /// The key `kid` names, fetching the keys again first when it is not among them and the last
    /// fetch is at least `min_gap` old. A token with no `kid` takes the only key there is.
    async fn key(&self, kid: Option<&str>) -> Result<Key, String> {
        if let Some(key) = self.lookup(kid)? {
            return Ok(key);
        }
        self.fetch_if_due().await;
        match self.lookup(kid)? {
            Some(key) => Ok(key),
            None if self.keys.read().expect("not poisoned").is_empty() => {
                Err(format!("no keys from issuer {} yet", self.settings.issuer))
            }
            None => Err(format!(
                "issuer {} has no key {}",
                self.settings.issuer,
                shorten(kid.unwrap_or_default())
            )),
        }
    }

    fn lookup(&self, kid: Option<&str>) -> Result<Option<Key>, String> {
        let keys = self.keys.read().expect("not poisoned");
        match kid {
            Some(kid) => Ok(keys.iter().find(|k| k.kid.as_deref() == Some(kid)).cloned()),
            None if keys.len() > 1 => Err("the token names no kid, and the issuer has several keys".into()),
            None => Ok(keys.first().cloned()),
        }
    }

    /// Fetches the keys unless the last fetch is younger than `min_gap`. Returns whether it
    /// fetched them.
    async fn fetch_if_due(&self) -> bool {
        let mut last = self.last_fetch.lock().await;
        if last.is_some_and(|at| at.elapsed() < self.timing.min_gap) {
            return false;
        }
        *last = Some(Instant::now());
        self.fetches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let issuer = &self.settings.issuer;
        match tokio::time::timeout(self.timing.timeout, fetch_keys(&self.settings, &self.tls)).await {
            Ok(Ok(keys)) => {
                let count = keys.len();
                *self.keys.write().expect("not poisoned") = keys;
                event!(
                    Debug, "oidc_keys", { issuer: issuer, keys: count },
                    "fetched {count} keys of issuer {issuer}"
                );
                true
            }
            Ok(Err(e)) => {
                event!(
                    Warn, "oidc_keys_failed", { issuer: issuer, error: e },
                    "cannot fetch the keys of issuer {issuer}: {e}"
                );
                false
            }
            Err(_) => {
                event!(
                    Warn, "oidc_keys_failed", { issuer: issuer, error: "timed out" },
                    "cannot fetch the keys of issuer {issuer}: timed out"
                );
                false
            }
        }
    }
}

/// A token split into its parts, its header and payload read but nothing checked.
struct Parsed<'a> {
    signed: &'a str,
    signature: Vec<u8>,
    header: Value,
    payload: Value,
}

impl<'a> Parsed<'a> {
    fn new(token: &'a str) -> Result<Self, String> {
        let mut parts = token.split('.');
        let (Some(header), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("the token is not a JWT".into());
        };
        let json = |part: &str| -> Result<Value, String> {
            let bytes = B64.decode(part).map_err(|_| "the token is not base64url")?;
            serde_json::from_slice(&bytes).map_err(|_| "the token is not JSON".to_string())
        };
        Ok(Parsed {
            signed: &token[..header.len() + 1 + payload.len()],
            signature: B64
                .decode(signature)
                .map_err(|_| "the token's signature is not base64url")?,
            header: json(header)?,
            payload: json(payload)?,
        })
    }

    fn kid(&self) -> Option<&str> {
        self.header["kid"].as_str()
    }
}

/// The signature, the claims, the role and the database of `parsed`, against `key`.
fn check(
    parsed: &Parsed<'_>,
    key: &Key,
    settings: &IssuerSettings,
    database: &str,
    now: f64,
) -> Result<Admitted, String> {
    let alg = parsed.header["alg"].as_str().unwrap_or("none");
    if !parsed.header["crit"].is_null() {
        return Err("the token has critical headers".into());
    }
    if key.alg.as_deref().is_some_and(|a| a != alg) {
        return Err(format!(
            "the key is for {}, the token is {}",
            key.alg.as_deref().unwrap_or_default(),
            shorten(alg)
        ));
    }
    let message = parsed.signed.as_bytes();
    let signature = &parsed.signature;
    let checked = match (alg, &key.jwk) {
        ("RS256", Jwk::Rsa { n, e }) => {
            RsaPublicKeyComponents { n, e }.verify(&RSA_PKCS1_2048_8192_SHA256, message, signature)
        }
        ("ES256", Jwk::P256(point)) => {
            UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point).verify(message, signature)
        }
        ("EdDSA", Jwk::Ed25519(x)) => UnparsedPublicKey::new(&ED25519, x).verify(message, signature),
        ("RS256" | "ES256" | "EdDSA", _) => return Err(format!("the key does not fit algorithm {alg}")),
        _ => return Err(format!("algorithm {} is not accepted", shorten(alg))),
    };
    checked.map_err(|_| "the token's signature does not verify".to_string())?;

    let claims = &parsed.payload;
    if claims["iss"].as_str() != Some(settings.issuer.as_str()) {
        return Err("the token is from another issuer".into());
    }
    let audience = &settings.audience;
    let aud_ok = match &claims["aud"] {
        Value::String(aud) => aud == audience,
        Value::Array(auds) => auds.iter().any(|a| a.as_str() == Some(audience)),
        _ => false,
    };
    if !aud_ok {
        return Err(format!("the token is not for audience {audience}"));
    }
    let exp = claims["exp"].as_f64().ok_or("the token has no exp")?;
    if now >= exp + LEEWAY_SECS {
        return Err("the token has expired".into());
    }
    if let Some(nbf) = claims["nbf"].as_f64()
        && now + LEEWAY_SECS < nbf
    {
        return Err("the token is not valid yet".into());
    }

    let claim = &settings.role_claim;
    let role = claims[claim.as_str()]
        .as_str()
        .ok_or_else(|| format!("the token's {claim} is not a string"))?;
    if role.is_empty() || role.len() > MAX_ROLE_LEN || role.contains('\0') {
        return Err(format!(
            "the token's {claim} is not a role name: empty, longer than {MAX_ROLE_LEN} bytes, or holding a NUL"
        ));
    }
    if !settings.roles.iter().any(|p| matches(p, role)) {
        return Err(format!("role {role} matches none of the issuer's roles"));
    }
    let database = match database {
        "" => role.to_string(),
        named => named.to_string(),
    };
    let admits = match &settings.databases {
        None => true,
        Some(names) => names.contains(&database),
    };
    if !admits {
        return Err(format!("the issuer's tokens do not admit database {database}"));
    }
    Ok(Admitted {
        role: role.to_string(),
        database,
    })
}

/// The TLS the issuer's requests use: its `ca_file`, or the system's certificates.
fn client_config(settings: &IssuerSettings) -> Result<Arc<ClientConfig>, String> {
    let roots = match &settings.ca_file {
        Some(path) => crate::pg_tls::ca_roots(path)?,
        None => {
            let found = rustls_native_certs::load_native_certs();
            let mut roots = RootCertStore::empty();
            roots.add_parsable_certificates(found.certs);
            if roots.is_empty() && settings.issuer.starts_with("https://") {
                return Err(format!(
                    "issuer {}: the system offers no certificates to check the issuer's against ({} errors); \
                     give a ca_file",
                    settings.issuer,
                    found.errors.len()
                ));
            }
            roots
        }
    };
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Fetches the keys in the background for as long as the provider lives.
fn spawn_refresh(provider: Weak<Provider>) {
    tokio::spawn(async move {
        loop {
            let Some(p) = provider.upgrade() else {
                return;
            };
            p.fetch_if_due().await;
            let wait = if p.keys.read().expect("not poisoned").is_empty() {
                p.timing.min_gap
            } else {
                p.timing.refresh
            };
            drop(p);
            tokio::time::sleep(wait).await;
        }
    });
}

/// The issuer's discovery document, then its key set.
async fn fetch_keys(settings: &IssuerSettings, tls: &Arc<ClientConfig>) -> Result<Vec<Key>, String> {
    let discovery = get_json(&discovery_url(&settings.issuer), tls).await?;
    if discovery["issuer"].as_str() != Some(settings.issuer.as_str()) {
        return Err(format!(
            "the discovery document names issuer {}, not {}",
            discovery["issuer"].as_str().map_or("(none)".into(), shorten),
            settings.issuer
        ));
    }
    let jwks_uri = discovery["jwks_uri"]
        .as_str()
        .ok_or("the discovery document has no jwks_uri")?;
    parse_jwks(&get_json(jwks_uri, tls).await?)
}

/// GETs `url` and reads its body as JSON: `https://`, or `http://` to this machine; status 200
/// only, no redirect followed, at most [`MAX_BODY`] bytes.
async fn get_json(url: &str, tls: &Arc<ClientConfig>) -> Result<Value, String> {
    let uri: Uri = url.parse().map_err(|_| format!("{url} is not a URL"))?;
    let host = uri.host().ok_or_else(|| format!("{url} names no host"))?.to_string();
    let https = match uri.scheme_str() {
        Some("https") => true,
        Some("http") if loopback(&host) => false,
        _ => return Err(format!("{url} is not https://")),
    };
    let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
    let path = uri.path_and_query().map_or("/", |p| p.as_str()).to_string();
    let authority = uri
        .authority()
        .map(|a| a.as_str().to_string())
        .unwrap_or_else(|| host.clone());
    let bare = host.trim_start_matches('[').trim_end_matches(']').to_string();
    let tcp = TcpStream::connect((bare.as_str(), port))
        .await
        .map_err(|e| format!("cannot connect to {authority}: {e}"))?;
    let request = Request::get(path)
        .header(hyper::header::HOST, authority)
        .header(hyper::header::ACCEPT, "application/json")
        .body(Empty::<Bytes>::new())
        .map_err(|e| e.to_string())?;
    let (status, body) = if https {
        let name = ServerName::try_from(bare).map_err(|e| format!("{url}: {e}"))?;
        let stream = TlsConnector::from(tls.clone())
            .connect(name, tcp)
            .await
            .map_err(|e| format!("TLS with {url}: {e}"))?;
        send(stream, request).await?
    } else {
        send(tcp, request).await?
    };
    if status != StatusCode::OK {
        return Err(format!("{url} answered {status}"));
    }
    serde_json::from_slice(&body).map_err(|_| format!("{url} did not answer JSON"))
}

async fn send<S>(io: S, request: Request<Empty<Bytes>>) -> Result<(StatusCode, Bytes), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(conn);
    let response = sender.send_request(request).await.map_err(|e| e.to_string())?;
    let status = response.status();
    let body = Limited::new(response.into_body(), MAX_BODY)
        .collect()
        .await
        .map_err(|e| format!("reading the answer: {e}"))?
        .to_bytes();
    Ok((status, body))
}

/// `text` cut to 64 characters, for a log line that quotes what a token says.
fn shorten(text: &str) -> String {
    text.chars().take(64).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_names_and_patterns() {
        assert!(matches("shop", "shop") && !matches("shop", "shop2"));
        assert!(matches("shop_*", "shop_") && matches("shop_*", "shop_ro"));
        assert!(!matches("shop_*", "shop"));
        assert!(matches("*", "anything") && matches("*_ro", "shop_ro"));
        assert!(matches("shop_*_ro", "shop_a_ro") && matches("shop_*_ro", "shop__ro"));
        assert!(!matches("shop_*_ro", "shop_ro") && !matches("shop_*_ro", "shop_a_rw"));
        assert!(matches("a*b*c", "aXbYc") && matches("a*b*c", "abc") && !matches("a*b*c", "acb"));
        assert!(matches("a**", "a"));
    }

    #[test]
    fn fetches_plain_http_only_on_this_machine() {
        assert!(loopback("127.0.0.1") && loopback("[::1]") && loopback("localhost"));
        assert!(!loopback("login.example.com") && !loopback("10.0.0.1"));
        assert_eq!(
            discovery_url("https://login.example.com/"),
            "https://login.example.com/.well-known/openid-configuration"
        );
        assert_eq!(
            discovery_url("https://kc/realms/shop"),
            "https://kc/realms/shop/.well-known/openid-configuration"
        );
    }

    #[test]
    fn reads_the_keys_it_checks_and_passes_over_the_rest() {
        let x = B64.encode([7u8; 32]);
        let doc = serde_json::json!({ "keys": [
            { "kty": "OKP", "crv": "Ed25519", "kid": "a", "x": x },
            { "kty": "EC", "crv": "P-256", "kid": "b", "alg": "ES256", "x": x, "y": x },
            { "kty": "RSA", "kid": "c", "n": "AQAB", "e": "AQAB" },
            { "kty": "RSA", "kid": "enc", "use": "enc", "n": "AQAB", "e": "AQAB" },
            { "kty": "EC", "crv": "P-384", "kid": "d", "x": x, "y": x },
            { "kty": "oct", "kid": "e", "k": x },
        ]});
        let keys = parse_jwks(&doc).unwrap();
        let kids: Vec<_> = keys.iter().map(|k| k.kid.clone().unwrap()).collect();
        assert_eq!(kids, ["a", "b", "c"]);
        assert_eq!(keys[1].alg.as_deref(), Some("ES256"));
        assert!(matches!(&keys[1].jwk, Jwk::P256(p) if p.len() == 65 && p[0] == 4));
        assert!(parse_jwks(&serde_json::json!({})).is_err());
        let short = serde_json::json!({ "keys": [{ "kty": "EC", "crv": "P-256", "x": "AQAB", "y": "AQAB" }] });
        assert!(parse_jwks(&short).is_err());
        let bad = serde_json::json!({ "keys": [{ "kty": "OKP", "crv": "Ed25519", "x": "!" }] });
        assert!(parse_jwks(&bad).is_err());
    }
}
