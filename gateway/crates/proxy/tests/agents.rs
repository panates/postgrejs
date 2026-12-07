//! The agents' side of the binary: `agent-key`, a proxy that has an agents' listener and no
//! upstream, and the registration key file read again on `SIGHUP`. The tunnel itself is tested
//! in the core crate, against a fake agent.

mod common;

use std::path::PathBuf;
use std::process::Stdio;

use common::{Proxy, WAIT, gateway, startup_message};
use fastwebsockets::{Frame, OpCode, Payload};
use postgrejs_gateway_protocol::TUNNEL_SUBPROTOCOL;
use postgrejs_gateway_protocol::keys::{KEY_PREFIX, Keys};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Writes `text` to a file of this test's own and returns its path.
fn keys_file(name: &str, text: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("postgrejs-gateway-agents-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

/// Runs `agent-key` with `databases`: its exit status, standard output and standard error.
async fn agent_key(databases: &[&str]) -> (bool, String, String) {
    let output = gateway()
        .arg("agent-key")
        .args(databases)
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

/// A new key admitted to `databases`, and its line for the registration key file.
async fn new_key(databases: &[&str]) -> (String, String) {
    let (ok, out, _) = agent_key(databases).await;
    assert!(ok);
    let mut lines = out.lines();
    let key = lines.next().unwrap().to_string();
    let line = lines.next().unwrap().to_string();
    (key, line)
}

/// Starts a proxy with no upstream and an agents' listener admitting the keys in `keys`, and
/// returns it with the agents' listener's address.
async fn start(keys: &PathBuf) -> (Proxy, String) {
    let mut command = gateway();
    command
        .args(["--listen", "127.0.0.1:0", "--agents-listen", "127.0.0.1:0"])
        .arg("--registration-keys-file")
        .arg(keys);
    let mut proxy = Proxy::spawn(command).await;
    let line = timeout(WAIT, proxy.stdout.next_line()).await.unwrap().unwrap().unwrap();
    let addr = line.strip_prefix("agents listening on ws://").unwrap().to_string();
    (proxy, addr)
}

/// The status line the agents' listener answers a tunnel handshake carrying `key` with.
async fn handshake_status(addr: &str, key: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Protocol: {TUNNEL_SUBPROTOCOL}\r\nAuthorization: Bearer {key}\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut line = String::new();
    timeout(WAIT, BufReader::new(stream).read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    line.trim_end().to_string()
}

#[tokio::test]
async fn makes_a_registration_key_and_its_line() {
    let (ok, out, err) = agent_key(&["shop", "accounting"]).await;
    assert!(ok, "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    let (key, line) = (lines[0], lines[1]);
    assert!(key.starts_with(KEY_PREFIX));
    assert!(line.ends_with("  shop accounting"));
    let grant = Keys::parse(line).unwrap().find(key).cloned().unwrap();
    assert!(grant.admits("shop") && !grant.admits("hr"));
    // The explanations go to standard error, so that the output can be redirected as it is.
    assert!(err.contains("keep it secret") && !err.contains(key));

    let (ok, out, err) = agent_key(&["*", "shop"]).await;
    assert!(!ok && out.is_empty());
    assert_eq!(err.trim_end(), "* stands alone, without other databases");

    let (ok, _, err) = agent_key(&[]).await;
    assert!(!ok && err.contains("<DATABASE>"), "{err}");
}

/// With no upstream and no agent, a login is refused as a database that does not exist, and the
/// agents' listener admits only a key in the file.
#[tokio::test]
async fn runs_with_agents_alone() {
    let (key, line) = new_key(&["shop"]).await;
    let path = keys_file("alone.keys", &format!("{line}\n"));
    let (proxy, agents) = start(&path).await;

    assert_eq!(
        handshake_status(&agents, &key).await,
        "HTTP/1.1 101 Switching Protocols"
    );
    let (other, _) = new_key(&["shop"]).await;
    assert_eq!(handshake_status(&agents, &other).await, "HTTP/1.1 401 Unauthorized");

    let mut client = proxy.connect().await;
    let startup = startup_message("alice", "shop");
    client
        .write_frame(Frame::binary(Payload::Borrowed(&startup)))
        .await
        .unwrap();
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(frame.opcode, OpCode::Binary);
    let reply = String::from_utf8_lossy(&frame.payload).to_string();
    assert!(reply.starts_with('E') && reply.contains("3D000"), "{reply}");
}

/// `SIGHUP` reads the registration key file again: a key taken out of it is refused from then
/// on, and a file with errors leaves the keys as they were.
#[cfg(unix)]
#[tokio::test]
async fn reloads_the_registration_keys_on_sighup() {
    let (old, old_line) = new_key(&["shop"]).await;
    let (new, new_line) = new_key(&["*"]).await;
    let path = keys_file("reloaded.keys", &format!("{old_line}\n"));
    let (mut proxy, agents) = start(&path).await;
    assert_eq!(handshake_status(&agents, &new).await, "HTTP/1.1 401 Unauthorized");

    let pid = proxy.child.id().unwrap().to_string();
    let hangup = || async {
        let status = tokio::process::Command::new("kill")
            .args(["-HUP", &pid])
            .status()
            .await
            .unwrap();
        assert!(status.success());
    };
    let line_containing = async |proxy: &mut Proxy, text: &str| loop {
        let line = timeout(WAIT, proxy.stderr.next_line()).await.unwrap().unwrap().unwrap();
        if line.contains(text) {
            return line;
        }
    };

    std::fs::write(&path, format!("{new_line}\n")).unwrap();
    hangup().await;
    assert_eq!(
        line_containing(&mut proxy, "registration keys").await,
        "reload: 1 registration keys; closed 0 agents' tunnels"
    );
    assert_eq!(handshake_status(&agents, &old).await, "HTTP/1.1 401 Unauthorized");
    assert_eq!(
        handshake_status(&agents, &new).await,
        "HTTP/1.1 101 Switching Protocols"
    );

    std::fs::write(&path, "not a key\n").unwrap();
    hangup().await;
    line_containing(&mut proxy, "nothing changed").await;
    assert_eq!(
        handshake_status(&agents, &new).await,
        "HTTP/1.1 101 Switching Protocols"
    );
}
