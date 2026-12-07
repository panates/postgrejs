//! A token login: a connection with a live session token reaches PostgreSQL 18 without the
//! password. The proxy issues a one-time ticket, sends it to the agent in the `StartupMessage`,
//! and answers the server's `OAUTHBEARER` request with it itself. The PostgreSQL validator module
//! asks the agent whether the ticket is good. Design: docs/decisions/gateway.md, "Token
//! logins on PostgreSQL 18".

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::agents::{AgentLink, ConnRead, ConnWrite, Target};
use crate::wire::{OAUTHBEARER, as_access_login, first_message_len, offers_oauth, with_ticket};

/// How long the exchange with the server may take, the validator's question included.
pub const TOKEN_LOGIN_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest the server's messages before and during the exchange may be.
const MAX_EXCHANGE: usize = 64 * 1024;

/// A connection to the server that the token has logged in, and what the server sent after the
/// exchange: its `AuthenticationOk` and whatever came behind it, for the client.
pub(crate) struct TokenLogin {
    pub read: ConnRead,
    pub write: ConnWrite,
    pub preread: Vec<u8>,
}

/// Logs in through `link`'s token route for session `sid`, `received` being the client's bytes
/// so far, its `StartupMessage` first. An `access_login` is marked for the agent to check its role.
///
/// # Errors
///
/// Why the token login did not work, for the log. The client has seen nothing of it, and the
/// caller logs in again through the agent's usual route.
pub(crate) async fn token_login(
    link: &Arc<AgentLink>,
    received: &[u8],
    sid: &str,
    access_login: bool,
) -> Result<TokenLogin, String> {
    tokio::time::timeout(TOKEN_LOGIN_TIMEOUT, exchange(link, received, sid, access_login))
        .await
        .map_err(|_| format!("the server did not finish within {TOKEN_LOGIN_TIMEOUT:?}"))?
}

async fn exchange(link: &Arc<AgentLink>, received: &[u8], sid: &str, access_login: bool) -> Result<TokenLogin, String> {
    let len = first_message_len(received)
        .ok()
        .flatten()
        .ok_or("the first message is not complete")?;
    let ticket = new_ticket();
    let mut first = with_ticket(&received[..len], &ticket, sid).map_err(|e| e.to_string())?;
    if access_login {
        first = as_access_login(&first).map_err(|e| e.to_string())?;
    }
    first.extend_from_slice(&received[len..]);
    let (mut read, mut write) = Target::Agent(link.clone())
        .connect()
        .await
        .map_err(|e| format!("cannot open a stream to the agent: {e}"))?;
    write.write_all(&first).await.map_err(|e| e.to_string())?;

    let mut bytes = Vec::new();
    let offered = loop {
        if let Some(offered) = offers_oauth(&bytes).map_err(|e| e.to_string())? {
            break offered;
        }
        fill(&mut read, &mut bytes).await?;
    };
    if !offered {
        return Err(match error_message(&bytes) {
            Some(message) => format!("the server refused the login: {message}"),
            None => "the token route did not ask for an OAuth token; give it an oauth line in pg_hba.conf".into(),
        });
    }
    // The server waits for the answer now, so nothing came behind its request.
    bytes.clear();
    write
        .write_all(&sasl_initial_response(&ticket))
        .await
        .map_err(|e| e.to_string())?;

    let (kind, body, used) = loop {
        if let Some((kind, body)) = first_complete(&bytes) {
            break (kind, body.to_vec(), 5 + body.len());
        }
        fill(&mut read, &mut bytes).await?;
    };
    match (kind, body.get(..4)) {
        (b'R', Some([0, 0, 0, 0])) => Ok(TokenLogin {
            read,
            write,
            preread: bytes,
        }),
        // SASLContinue, carrying the error: the client answers it with a lone separator, and the
        // server then ends the login with an ErrorResponse.
        (b'R', Some([0, 0, 0, 11])) => {
            let _ = write.write_all(&sasl_response(b"\x01")).await;
            let mut rest = bytes[used..].to_vec();
            let refusal = loop {
                if let Some((b'E', body)) = first_complete(&rest) {
                    break error_text(body);
                }
                if fill(&mut read, &mut rest).await.is_err() {
                    break None;
                }
            };
            Err(match refusal {
                Some(message) => format!("the server refused the ticket: {message}"),
                None => "the server refused the ticket".into(),
            })
        }
        (b'E', _) => Err(format!(
            "the server refused the ticket: {}",
            error_text(&body).unwrap_or_default()
        )),
        (kind, _) => Err(format!(
            "the server answered the ticket with a message of type {:?}",
            kind as char
        )),
    }
}

/// Reads more of the server's bytes into `bytes`.
async fn fill(read: &mut ConnRead, bytes: &mut Vec<u8>) -> Result<(), String> {
    if bytes.len() > MAX_EXCHANGE {
        return Err("the server's answer is too long for a login".into());
    }
    let mut buf = [0u8; 4096];
    match read.read(&mut buf).await {
        Ok(0) => Err("the server hung up during the login".into()),
        Ok(n) => {
            bytes.extend_from_slice(&buf[..n]);
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// 32 random bytes in base64url: the characters PostgreSQL accepts in a bearer token.
fn new_ticket() -> String {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system's random number generator works");
    B64.encode(bytes)
}

/// The `SASLInitialResponse` that presents `ticket` as an `OAUTHBEARER` token (RFC 7628).
pub fn sasl_initial_response(ticket: &str) -> Vec<u8> {
    let data = format!("n,,\x01auth=Bearer {ticket}\x01\x01");
    let mut body = Vec::with_capacity(OAUTHBEARER.len() + 5 + data.len());
    body.extend_from_slice(OAUTHBEARER.as_bytes());
    body.push(0);
    body.extend_from_slice(&(data.len() as u32).to_be_bytes());
    body.extend_from_slice(data.as_bytes());
    message(b'p', &body)
}

/// A `SASLResponse` carrying `data`.
fn sasl_response(data: &[u8]) -> Vec<u8> {
    message(b'p', data)
}

fn message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(kind);
    out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// The type and body of the first message in `buf`, once it has arrived whole.
fn first_complete(buf: &[u8]) -> Option<(u8, &[u8])> {
    let head = buf.get(..5)?;
    let len = u32::from_be_bytes(head[1..5].try_into().expect("four bytes")) as usize;
    let body = buf.get(5..1 + len.max(4))?;
    Some((head[0], body))
}

/// The message of the `ErrorResponse` among the server's first messages in `buf`, if one is
/// there.
fn error_message(buf: &[u8]) -> Option<String> {
    let mut pos = 0;
    while let Some((kind, body)) = first_complete(&buf[pos..]) {
        if kind == b'E' {
            return error_text(body);
        }
        pos += 1 + 4 + body.len();
    }
    None
}

/// The `M` field of an `ErrorResponse` body.
fn error_text(body: &[u8]) -> Option<String> {
    body.split(|&b| b == 0)
        .find_map(|field| field.strip_prefix(b"M"))
        .map(|m| String::from_utf8_lossy(m).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_the_initial_response_rfc_7628_shows() {
        let response = sasl_initial_response("abc");
        let data = b"n,,\x01auth=Bearer abc\x01\x01";
        let mut expected = b"OAUTHBEARER\0".to_vec();
        expected.extend_from_slice(&(data.len() as u32).to_be_bytes());
        expected.extend_from_slice(data);
        assert_eq!(response, message(b'p', &expected));
    }

    #[test]
    fn makes_tickets_postgresql_accepts() {
        let (a, b) = (new_ticket(), new_ticket());
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(a.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
    }

    #[test]
    fn reads_the_server_messages_it_needs() {
        let error = message(b'E', b"SFATAL\0C28000\0Mno\0\0");
        assert_eq!(first_complete(&error[..6]), None);
        assert_eq!(first_complete(&error), Some((b'E', &error[5..])));
        let notice = message(b'v', &[0; 8]);
        assert_eq!(error_message(&[notice.clone(), error].concat()), Some("no".into()));
        assert_eq!(error_message(&notice), None);
        assert_eq!(error_text(b"SFATAL\0\0"), None);
    }
}
