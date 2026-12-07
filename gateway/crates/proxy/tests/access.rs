//! The binary's side of access tokens: `access-token`, the access token file in the
//! configuration, and the file read again on `SIGHUP`. The login itself is tested in the core
//! crate, against a fake agent.

mod common;

use std::path::PathBuf;
use std::process::Stdio;

use common::gateway;
use postgrejs_gateway_core::access::{self, AccessTokens, TOKEN_PREFIX};

/// Writes `text` to a file of this test's own and returns its path.
fn tokens_file(name: &str, text: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("postgrejs-gateway-access-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

/// Runs `access-token` with `args`: its exit status, standard output and standard error.
async fn access_token(args: &[&str]) -> (bool, String, String) {
    let output = gateway()
        .arg("access-token")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[tokio::test]
async fn makes_an_access_token_and_its_line() {
    let (ok, out, err) = access_token(&["kiosk", "shop", "accounting"]).await;
    assert!(ok, "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    let (token, line) = (lines[0], lines[1]);
    assert!(token.starts_with(TOKEN_PREFIX));
    assert!(line.ends_with("  kiosk  shop,accounting"), "{line}");
    let tokens = AccessTokens::parse(line).unwrap();
    let grant = tokens.find(token).unwrap();
    assert_eq!(grant.role, "kiosk");
    assert!(grant.admits("accounting") && !grant.admits("hr"));
    assert!(err.contains("keep it secret") && !err.contains(token));

    let (ok, out, err) = access_token(&["kiosk", "*", "--expires", "90d"]).await;
    assert!(ok, "{err}");
    let line = out.lines().nth(1).unwrap();
    let expires = access::format_date(access::today() + 90);
    assert!(line.ends_with(&format!("  kiosk  *  {expires}")), "{line}");

    let (ok, out, err) = access_token(&["kiosk", "shop", "--expires", "soon"]).await;
    assert!(!ok && out.is_empty());
    assert!(err.starts_with("--expires: "), "{err}");

    let (ok, out, err) = access_token(&["kiosk", "*", "shop"]).await;
    assert!(!ok && out.is_empty(), "{err}");

    let (ok, _, err) = access_token(&["kiosk"]).await;
    assert!(!ok && err.contains("<DATABASE>"), "{err}");
}

/// A proxy refuses to start with an access token file it cannot read, and `--print-config`
/// shows the file under `[access]`.
#[tokio::test]
async fn reads_the_access_token_file_with_the_configuration() {
    let bad = tokens_file("bad.tokens", "not-a-hash kiosk shop\n");
    let output = gateway()
        .args(["--upstream", "127.0.0.1:1", "--check", "--access-tokens-file"])
        .arg(&bad)
        .output()
        .await
        .unwrap();
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success());
    assert!(err.contains(&format!("{}: line 1: not-a-hash", bad.display())), "{err}");

    let good = tokens_file("good.tokens", "");
    let output = gateway()
        .args(["--upstream", "127.0.0.1:1", "--print-config", "--access-tokens-file"])
        .arg(&good)
        .output()
        .await
        .unwrap();
    let out = String::from_utf8(output.stdout).unwrap();
    assert!(
        out.contains(&format!("[access]\ntokens_file = \"{}\"", good.display())),
        "{out}"
    );
}

/// Reading the access token file again on `SIGHUP`, which only Unix sends.
#[cfg(unix)]
mod sighup {
    use super::*;

    use common::{Proxy, WAIT};
    use fastwebsockets::{Frame, OpCode, Payload};
    use postgrejs_gateway_core::wire::ACCESS_TOKEN_PARAMETER;
    use tokio::time::timeout;

    /// A new token for `role` admitted to `databases`, and its line for the access token file.
    async fn new_token(role: &str, databases: &[&str]) -> (String, String) {
        let args: Vec<&str> = std::iter::once(role).chain(databases.iter().copied()).collect();
        let (ok, out, err) = access_token(&args).await;
        assert!(ok, "{err}");
        let mut lines = out.lines();
        (lines.next().unwrap().to_string(), lines.next().unwrap().to_string())
    }

    /// Sends a login for shop with `token` and no role, and returns the reason the proxy logs for
    /// refusing it.
    async fn refused_because(proxy: &mut Proxy, token: &str) -> String {
        let mut body = 196_608u32.to_be_bytes().to_vec();
        for (k, v) in [("database", "shop"), (ACCESS_TOKEN_PARAMETER, token)] {
            body.extend_from_slice(k.as_bytes());
            body.push(0);
            body.extend_from_slice(v.as_bytes());
            body.push(0);
        }
        body.push(0);
        let mut startup = ((body.len() + 4) as u32).to_be_bytes().to_vec();
        startup.extend(body);

        let mut client = proxy.connect().await;
        client
            .write_frame(Frame::binary(Payload::Borrowed(&startup)))
            .await
            .unwrap();
        let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
        assert_eq!(frame.opcode, OpCode::Binary);
        let reply = String::from_utf8_lossy(&frame.payload).to_string();
        assert!(reply.starts_with('E') && reply.contains("C28000"), "{reply}");
        let line = proxy.next_event().await;
        assert!(!line.contains(token), "the log never holds the token: {line}");
        line.split_once(" refused: ").unwrap().1.to_string()
    }

    /// `SIGHUP` reads the access token file again: a token taken out of it is unknown from then on,
    /// and one added is known. With no agent here, a known token still gets no login.
    #[tokio::test]
    async fn reloads_the_access_tokens_on_sighup() {
        let (old, old_line) = new_token("kiosk", &["shop"]).await;
        let (new, new_line) = new_token("kiosk", &["shop"]).await;
        let path = tokens_file("reloaded.tokens", &format!("{old_line}\n"));
        let mut command = gateway();
        command
            .args(["--listen", "127.0.0.1:0", "--upstream", "127.0.0.1:1"])
            .arg("--access-tokens-file")
            .arg(&path);
        let mut proxy = Proxy::spawn(command).await;
        let no_agent = "no agent that takes access token logins serves database shop";
        assert_eq!(refused_because(&mut proxy, &old).await, no_agent);
        assert_eq!(refused_because(&mut proxy, &new).await, "unknown access token");

        std::fs::write(&path, format!("{new_line}\n")).unwrap();
        let pid = proxy.child.id().unwrap().to_string();
        let status = tokio::process::Command::new("kill")
            .args(["-HUP", &pid])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        loop {
            let line = timeout(WAIT, proxy.stderr.next_line()).await.unwrap().unwrap().unwrap();
            if line.contains("access tokens") {
                assert_eq!(
                    line,
                    "reload: 1 access tokens; ended 0 sessions opened with a token no longer in the file"
                );
                break;
            }
        }
        assert_eq!(refused_because(&mut proxy, &old).await, "unknown access token");
        assert_eq!(refused_because(&mut proxy, &new).await, no_agent);
    }
}
