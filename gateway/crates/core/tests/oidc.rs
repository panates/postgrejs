//! Identity provider tokens against a fake provider on this machine: the three algorithms, every
//! check a token can fail, a rotated key, the limit on fetches, and a provider that is down or
//! names another issuer.

mod common;

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use common::idp::{Idp, Signer};
use postgrejs_gateway_core::oidc::{Admitted, IssuerSettings, Oidc, Timing};
use postgrejs_gateway_core::token::unix_now;
use ring::hmac;
use serde_json::{Value, json};

fn settings(issuer: &str) -> IssuerSettings {
    IssuerSettings {
        issuer: issuer.to_string(),
        audience: "postgrejs".into(),
        role_claim: "pg_role".into(),
        roles: vec!["shop_*_ro".into(), "kiosk".into()],
        databases: Some(vec!["shop".into(), "kiosk".into()]),
        ca_file: None,
    }
}

fn timing(min_gap: Duration) -> Timing {
    Timing {
        refresh: Duration::from_secs(3600),
        min_gap,
        timeout: Duration::from_secs(2),
    }
}

/// Claims that pass, for `role`.
fn claims(issuer: &str, role: &str) -> Value {
    let now = unix_now();
    json!({ "iss": issuer, "aud": "postgrejs", "sub": "u-1", "pg_role": role, "iat": now, "exp": now + 300 })
}

/// Waits until `oidc` has fetched its keys at least `n` times in all.
async fn until_fetched(oidc: &Oidc, n: u64) {
    tokio::time::timeout(common::WAIT, async {
        while oidc.fetches().values().sum::<u64>() < n {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

/// Checks `token` until the keys have arrived, for the first check after the start.
async fn check_soon(oidc: &Oidc, token: &str, database: &str) -> Result<Admitted, String> {
    let mut result = oidc.check(token, database).await;
    for _ in 0..200 {
        match &result {
            Err(e) if e.contains("yet") => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                result = oidc.check(token, database).await;
            }
            _ => break,
        }
    }
    result
}

#[tokio::test]
async fn takes_rs256_es256_and_eddsa() {
    let (rsa, p256, ed) = (Signer::rsa(), Signer::p256(), Signer::ed25519());
    let idp = Idp::start(json!({ "keys": [rsa.jwk("r"), p256.jwk("p"), ed.jwk("e")] })).await;
    let oidc = Oidc::start(vec![settings(&idp.issuer)], timing(Duration::from_secs(60))).unwrap();

    for (signer, kid) in [(&rsa, "r"), (&p256, "p"), (&ed, "e")] {
        let token = signer.token_for(kid, &claims(&idp.issuer, "shop_a_ro"));
        let admitted = check_soon(&oidc, &token, "shop").await;
        assert_eq!(
            admitted,
            Ok(Admitted {
                role: "shop_a_ro".into(),
                database: "shop".into()
            }),
            "{}",
            signer.alg()
        );
    }
    // aud as an array, and no database named: the role's own.
    let mut c = claims(&idp.issuer, "kiosk");
    c["aud"] = json!(["account", "postgrejs"]);
    let admitted = oidc.check(&ed.token_for("e", &c), "").await.unwrap();
    assert_eq!((admitted.role.as_str(), admitted.database.as_str()), ("kiosk", "kiosk"));
    // A fractional exp is a NumericDate too.
    let mut c = claims(&idp.issuer, "kiosk");
    c["exp"] = json!(unix_now() as f64 + 30.5);
    assert!(oidc.check(&ed.token_for("e", &c), "kiosk").await.is_ok());
    assert_eq!(idp.key_requests(), 1);
}

#[tokio::test]
async fn refuses_every_token_that_fails_a_check() {
    let (rsa, ed) = (Signer::rsa(), Signer::ed25519());
    let idp = Idp::start(json!({ "keys": [rsa.jwk("r"), ed.jwk("e")] })).await;
    let oidc = Oidc::start(vec![settings(&idp.issuer)], timing(Duration::from_secs(60))).unwrap();
    let good = ed.token_for("e", &claims(&idp.issuer, "kiosk"));
    check_soon(&oidc, &good, "kiosk").await.unwrap();
    let now = unix_now() as f64;
    let iss = idp.issuer.as_str();

    let with = |change: &dyn Fn(&mut Value)| {
        let mut c = claims(iss, "kiosk");
        change(&mut c);
        ed.token_for("e", &c)
    };
    let rsa_jwk = rsa.jwk("r");
    let modulus = B64.decode(rsa_jwk["n"].as_str().unwrap()).unwrap();
    let hs256 = {
        let header = json!({ "alg": "HS256", "kid": "r" });
        let signed = format!(
            "{}.{}",
            B64.encode(header.to_string()),
            B64.encode(claims(iss, "kiosk").to_string())
        );
        let key = hmac::Key::new(hmac::HMAC_SHA256, &modulus);
        format!("{signed}.{}", B64.encode(hmac::sign(&key, signed.as_bytes())))
    };
    let unsigned = format!(
        "{}.{}.",
        B64.encode(json!({ "alg": "none", "kid": "e" }).to_string()),
        B64.encode(claims(iss, "kiosk").to_string())
    );
    let tampered = {
        let mut parts: Vec<String> = good.split('.').map(str::to_string).collect();
        parts[1] = B64.encode(claims(iss, "shop_x_ro").to_string());
        parts.join(".")
    };
    let cases: Vec<(&str, String, &str, &str)> = vec![
        ("expired", with(&|c| c["exp"] = json!(now - 61.0)), "kiosk", "expired"),
        ("no exp", with(&|c| c["exp"] = Value::Null), "kiosk", "no exp"),
        (
            "not yet",
            with(&|c| c["nbf"] = json!(now + 120.0)),
            "kiosk",
            "not valid yet",
        ),
        ("audience", with(&|c| c["aud"] = json!("other")), "kiosk", "audience"),
        ("none", unsigned, "kiosk", "not accepted"),
        ("hs256", hs256, "kiosk", "not accepted"),
        (
            "mismatch",
            ed.token(&json!({ "alg": "EdDSA", "kid": "r" }), &claims(iss, "kiosk")),
            "kiosk",
            "does not fit",
        ),
        ("signature", tampered, "kiosk", "does not verify"),
        (
            "crit",
            ed.token(
                &json!({ "alg": "EdDSA", "kid": "e", "crit": ["exp"] }),
                &claims(iss, "kiosk"),
            ),
            "kiosk",
            "critical",
        ),
        (
            "role",
            with(&|c| c["pg_role"] = json!("shop_a_rw")),
            "shop",
            "matches none",
        ),
        ("nul", with(&|c| c["pg_role"] = json!("kiosk\u{0}x")), "shop", "NUL"),
        (
            "long",
            with(&|c| c["pg_role"] = json!(format!("shop_{}_ro", "a".repeat(56)))),
            "shop",
            "longer",
        ),
        (
            "array",
            with(&|c| c["pg_role"] = json!(["kiosk"])),
            "shop",
            "not a string",
        ),
        ("database", good.clone(), "hr", "database hr"),
    ];
    for (case, token, database, why) in cases {
        let refused = oidc.check(&token, database).await.unwrap_err();
        assert!(refused.contains(why), "{case}: {refused}");
    }
    // A 63-byte role is still a role.
    let role63 = format!("shop_{}_ro", "a".repeat(55));
    assert_eq!(role63.len(), 63);
    assert!(
        oidc.check(&with(&|c| c["pg_role"] = json!(role63)), "shop")
            .await
            .is_ok()
    );

    // An issuer that is not configured is never asked anything.
    let before = idp.key_requests();
    let other = with(&|c| c["iss"] = json!("https://evil.example.com"));
    assert!(
        oidc.check(&other, "kiosk")
            .await
            .unwrap_err()
            .contains("not configured")
    );
    assert!(oidc.check("not-a-jwt", "kiosk").await.is_err());
    assert_eq!(idp.key_requests(), before);
}

/// A rotated key is fetched for the first token that names it, and the fetches from one issuer
/// stay `min_gap` apart however many unknown `kid`s arrive.
#[tokio::test]
async fn fetches_a_rotated_key_at_most_once_a_gap() {
    let gap = Duration::from_millis(300);
    let (old, new) = (Signer::ed25519(), Signer::p256());
    let idp = Idp::start(json!({ "keys": [old.jwk("old")] })).await;
    let oidc = Oidc::start(vec![settings(&idp.issuer)], timing(gap)).unwrap();
    let iss = idp.issuer.clone();
    check_soon(&oidc, &old.token_for("old", &claims(&iss, "kiosk")), "kiosk")
        .await
        .unwrap();
    assert_eq!(idp.key_requests(), 1);

    *idp.jwks.lock().unwrap() = json!({ "keys": [new.jwk("new")] });
    let rotated = new.token_for("new", &claims(&iss, "kiosk"));
    // Within the gap of the first fetch: not asked again.
    assert!(oidc.check(&rotated, "kiosk").await.unwrap_err().contains("no key new"));
    assert_eq!(idp.key_requests(), 1);
    tokio::time::sleep(gap + Duration::from_millis(50)).await;
    assert!(oidc.check(&rotated, "kiosk").await.is_ok());
    assert_eq!(idp.key_requests(), 2);
    // The old key is gone with the old key set.
    let stale = old.token_for("old", &claims(&iss, "kiosk"));
    assert!(oidc.check(&stale, "kiosk").await.is_err());

    tokio::time::sleep(gap + Duration::from_millis(50)).await;
    for kid in ["made-up-1", "made-up-2", "made-up-3"] {
        let token = new.token_for(kid, &claims(&iss, "kiosk"));
        assert!(oidc.check(&token, "kiosk").await.is_err());
    }
    assert_eq!(idp.key_requests(), 3, "one fetch for three unknown kids");
}

/// A provider that cannot be reached, or whose discovery document names another issuer, gives no
/// keys. Once its fetch has failed, its tokens are refused at once, with no new request, until the
/// gap has passed.
#[tokio::test]
async fn refuses_tokens_until_a_provider_gives_keys() {
    let ed = Signer::ed25519();
    let idp = Idp::start(json!({ "keys": [ed.jwk("e")] })).await;
    *idp.named_issuer.lock().unwrap() = "http://somewhere-else".into();
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/realms/down", listener.local_addr().unwrap())
    };
    let oidc = Oidc::start(
        vec![settings(&idp.issuer), settings(&closed)],
        timing(Duration::from_secs(60)),
    )
    .unwrap();
    until_fetched(&oidc, 2).await;
    for issuer in [&idp.issuer, &closed] {
        let token = ed.token_for("e", &claims(issuer, "kiosk"));
        // The first check may wait out the fetch still under way.
        let refused = oidc.check(&token, "kiosk").await.unwrap_err();
        assert!(refused.contains("no keys from issuer"), "{refused}");
        let started = std::time::Instant::now();
        let refused = oidc.check(&token, "kiosk").await.unwrap_err();
        assert!(refused.contains("no keys from issuer"), "{refused}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }
    assert_eq!(
        idp.key_requests(),
        0,
        "the key set of the wrong issuer is never asked for"
    );
    assert_eq!(oidc.fetches().values().sum::<u64>(), 2);
}

/// Over HTTPS the issuer's certificate is checked against its `ca_file`; without one, against the
/// system's, which do not know a self-signed one.
#[tokio::test]
async fn fetches_the_keys_over_https() {
    let signer = Signer::rsa();
    let (idp, cert) = Idp::start_tls(json!({ "keys": [signer.jwk("r")] })).await;
    let dir = std::env::temp_dir().join(format!("postgrejs-gateway-oidc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ca_file = dir.join("idp.pem");
    std::fs::write(&ca_file, cert).unwrap();
    let token = signer.token_for("r", &claims(&idp.issuer, "kiosk"));

    let trusted = IssuerSettings {
        ca_file: Some(ca_file),
        ..settings(&idp.issuer)
    };
    let oidc = Oidc::start(vec![trusted], timing(Duration::from_secs(60))).unwrap();
    let admitted = check_soon(&oidc, &token, "kiosk").await.unwrap();
    assert_eq!(admitted.role, "kiosk");
    assert_eq!(idp.key_requests(), 1);

    // The system's certificates, if it has any: the handshake fails, and no keys arrive.
    if let Ok(untrusted) = Oidc::start(vec![settings(&idp.issuer)], timing(Duration::from_secs(60))) {
        until_fetched(&untrusted, 1).await;
        let refused = untrusted.check(&token, "kiosk").await.unwrap_err();
        assert!(refused.contains("no keys from issuer"), "{refused}");
        assert_eq!(idp.key_requests(), 1);
    }
}
