//! The session token: a JWT signed with Ed25519 (`alg: EdDSA`), carrying the session id, the role,
//! the database, when it was issued, when it expires, and the format version. Nothing else goes
//! in, because anyone holding the token can read it.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde_json::{Value, json};

/// The token format this proxy issues and accepts, the `ver` claim.
pub const VERSION: u64 = 1;

/// What a token says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claims {
    /// The session id.
    pub sid: String,
    /// The PostgreSQL role the session logged in as.
    pub sub: String,
    /// The database the session logged in to.
    pub aud: String,
    /// When the token was issued, in seconds since the Unix epoch.
    pub iat: u64,
    /// When the token stops being accepted, in seconds since the Unix epoch.
    pub exp: u64,
}

/// Why a token was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenError {
    /// Not three base64url parts, not JSON, or a claim missing or of the wrong type.
    Malformed,
    /// Signed with a key this proxy does not know, or with another algorithm.
    UnknownKey,
    /// The signature does not match.
    BadSignature,
    /// Past its `exp`.
    Expired,
    /// A `ver` this proxy does not speak.
    Version,
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TokenError::Malformed => "malformed token",
            TokenError::UnknownKey => "token signed by an unknown key",
            TokenError::BadSignature => "bad token signature",
            TokenError::Expired => "expired token",
            TokenError::Version => "unsupported token version",
        })
    }
}

impl std::error::Error for TokenError {}

/// A proxy's signing key. A new one is made at every start; its private half never leaves memory.
pub struct Signer {
    kid: String,
    pair: Ed25519KeyPair,
}

impl fmt::Debug for Signer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signer").field("kid", &self.kid).finish_non_exhaustive()
    }
}

impl Signer {
    /// Generates a key pair and a random key id.
    ///
    /// # Panics
    ///
    /// When the operating system's random number generator fails.
    pub fn generate() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("the system random number generator works");
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("a key ring just made is valid");
        Signer {
            kid: random_hex(8),
            pair,
        }
    }

    /// The key id, the `kid` in every token this key signs.
    pub fn kid(&self) -> &str {
        &self.kid
    }

    /// The public half, 32 bytes.
    pub fn public_key(&self) -> &[u8] {
        self.pair.public_key().as_ref()
    }

    /// Signs `claims` into a token.
    pub fn issue(&self, claims: &Claims) -> String {
        let header = json!({ "alg": "EdDSA", "typ": "JWT", "kid": self.kid });
        let payload = json!({
            "sid": claims.sid,
            "sub": claims.sub,
            "aud": claims.aud,
            "iat": claims.iat,
            "exp": claims.exp,
            "ver": VERSION,
        });
        let signed = format!("{}.{}", B64.encode(header.to_string()), B64.encode(payload.to_string()));
        let signature = self.pair.sign(signed.as_bytes());
        format!("{signed}.{}", B64.encode(signature.as_ref()))
    }
}

/// Checks a token's signature, version and expiry against `now` (seconds since the Unix epoch),
/// looking its key up by `kid` with `key_for`, and returns its claims. Whether the session it
/// names still exists is the caller's to check.
///
/// # Errors
///
/// [`TokenError`] says which check failed.
pub fn verify(token: &str, key_for: impl Fn(&str) -> Option<Vec<u8>>, now: u64) -> Result<Claims, TokenError> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) = (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(TokenError::Malformed);
    };
    let signed = &token[..header.len() + 1 + payload.len()];
    let header = decode_json(header)?;
    if header["alg"] != "EdDSA" {
        return Err(TokenError::UnknownKey);
    }
    let kid = header["kid"].as_str().ok_or(TokenError::Malformed)?;
    let key = key_for(kid).ok_or(TokenError::UnknownKey)?;
    let signature = B64.decode(signature).map_err(|_| TokenError::Malformed)?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(signed.as_bytes(), &signature)
        .map_err(|_| TokenError::BadSignature)?;

    let payload = decode_json(payload)?;
    if payload["ver"].as_u64() != Some(VERSION) {
        return Err(TokenError::Version);
    }
    let text = |name: &str| payload[name].as_str().map(str::to_string).ok_or(TokenError::Malformed);
    let number = |name: &str| payload[name].as_u64().ok_or(TokenError::Malformed);
    let claims = Claims {
        sid: text("sid")?,
        sub: text("sub")?,
        aud: text("aud")?,
        iat: number("iat")?,
        exp: number("exp")?,
    };
    if now >= claims.exp {
        return Err(TokenError::Expired);
    }
    Ok(claims)
}

fn decode_json(part: &str) -> Result<Value, TokenError> {
    let bytes = B64.decode(part).map_err(|_| TokenError::Malformed)?;
    serde_json::from_slice(&bytes).map_err(|_| TokenError::Malformed)
}

/// Seconds since the Unix epoch.
pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// `bytes` random bytes from the operating system, as lowercase hex.
///
/// # Panics
///
/// When the operating system's random number generator fails.
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut buf)
        .expect("the system random number generator works");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(exp: u64) -> Claims {
        Claims {
            sid: "s1".into(),
            sub: "alice".into(),
            aud: "shop".into(),
            iat: 1_000,
            exp,
        }
    }

    fn key_of(signer: &Signer) -> impl Fn(&str) -> Option<Vec<u8>> + '_ {
        |kid| (kid == signer.kid()).then(|| signer.public_key().to_vec())
    }

    #[test]
    fn accepts_its_own_token_until_it_expires() {
        let signer = Signer::generate();
        let token = signer.issue(&claims(2_000));
        assert_eq!(verify(&token, key_of(&signer), 1_999), Ok(claims(2_000)));
        assert_eq!(verify(&token, key_of(&signer), 2_000), Err(TokenError::Expired));
    }

    #[test]
    fn uses_only_characters_a_subprotocol_name_may_hold() {
        let token = Signer::generate().issue(&claims(2_000));
        assert!(token.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)));
    }

    #[test]
    fn refuses_another_key_and_a_changed_token() {
        let signer = Signer::generate();
        let other = Signer::generate();
        let token = signer.issue(&claims(2_000));
        assert_eq!(verify(&token, key_of(&other), 1_500), Err(TokenError::UnknownKey));
        // Same kid, different key: a forged token.
        let forged = |_: &str| Some(other.public_key().to_vec());
        assert_eq!(verify(&token, forged, 1_500), Err(TokenError::BadSignature));

        let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
        let mut payload: Value = serde_json::from_slice(&B64.decode(&parts[1]).unwrap()).unwrap();
        payload["sub"] = json!("postgres");
        parts[1] = B64.encode(payload.to_string());
        assert_eq!(
            verify(&parts.join("."), key_of(&signer), 1_500),
            Err(TokenError::BadSignature)
        );
    }

    #[test]
    fn refuses_what_is_not_a_token() {
        let signer = Signer::generate();
        for token in ["", "a.b", "a.b.c.d", "!!.!!.!!", "e30.e30.AAAA"] {
            assert!(verify(token, key_of(&signer), 0).is_err(), "{token}");
        }
    }
}
