//! The messages on a tunnel's control stream, stream 0.
//!
//! Each message is a JSON object with a `type`, preceded by its length as a 4-byte big-endian
//! integer. The messages are rare and small, and JSON keeps them readable in a packet capture.
//! Fields a side does not know are ignored, and so is a message of a type it does not know, so a
//! newer side can add either without a new protocol version. A change the other side must
//! understand takes a version (see [`crate::version`]).

use serde::{Deserialize, Serialize};

/// The longest control message either side accepts, its length prefix not counted.
pub const MAX_MESSAGE: usize = 1024 * 1024;

/// A control message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    /// The agent's first message: the versions it speaks, who it is and what it serves.
    Hello {
        /// The newest tunnel version the agent speaks.
        v: u16,
        /// The oldest tunnel version the agent speaks; `v` when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_v: Option<u16>,
        /// A name for the log, such as `db-1.internal/4711`: the host and the process.
        agent: String,
        /// The databases it relays to.
        databases: Vec<Database>,
        /// Whether the agent takes token logins: it has a route to the server whose
        /// `pg_hba.conf` line says `oauth`, and the validator to check their tickets. Absent when
        /// it does not, so an older proxy reads the `hello` as before.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        token_logins: bool,
        /// Whether the agent checks the role of a login that presented an access token, and
        /// refuses one that is or can become a superuser, or has `REPLICATION` or `BYPASSRLS`.
        /// Absent when it does not, and a proxy then sends it no such login.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        access_logins: bool,
    },
    /// The proxy's answer to a `hello` it accepts.
    Welcome {
        /// The version both sides speak from now on.
        v: u16,
        /// The tunnel address of every proxy, this one included, for the agent to keep a tunnel
        /// to each. Empty when the proxy runs alone.
        proxies: Vec<String>,
        /// The address this proxy advertises, so that an agent that reached it through a shared
        /// name knows which of `proxies` it already has a tunnel to. Absent when the proxy
        /// advertises none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        address: Option<String>,
    },
    /// The proxy's answer to a `hello` it refuses. The proxy closes the tunnel after it.
    Refused {
        /// Why, for the agent's log.
        reason: String,
    },
    /// The agent's databases changed: a failover, a database created or dropped. Replaces the
    /// list the `hello` gave.
    Update { databases: Vec<Database> },
    /// The proxies changed. Replaces the list the `welcome` gave.
    Proxies { proxies: Vec<String> },
    /// The proxy is shutting down: it opens no more streams on this tunnel, and lets the open ones
    /// finish.
    Goaway,
    /// Asks the other side to answer with a `pong` carrying the same `id`.
    Ping { id: u64 },
    /// The answer to a `ping`.
    Pong { id: u64 },
    /// The proxy asks which of these roles can no longer log in.
    CheckRoles { roles: Vec<String> },
    /// The roles, among those asked about, that are gone, `NOLOGIN` or past `VALID UNTIL`.
    Locked { roles: Vec<String> },
    /// A message of a type this build does not know. It is read and ignored.
    #[serde(other)]
    Unknown,
}

/// A database an agent relays to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Database {
    /// Its name, as a `StartupMessage` gives it.
    pub name: String,
    /// The server's version, as `SHOW server_version` gives it.
    pub server_version: String,
    /// Whether the server takes writes.
    pub role: ServerRole,
}

/// Whether a server is a primary or a replica (`pg_is_in_recovery()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerRole {
    Primary,
    Replica,
}

/// A control stream that cannot go on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl Message {
    /// The message with its length prefix, ready to write.
    pub fn encode(&self) -> Vec<u8> {
        let body = serde_json::to_vec(self).expect("a message always serializes");
        let mut out = Vec::with_capacity(4 + body.len());
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend(body);
        out
    }
}

/// Reads control messages from bytes that arrive in pieces of any size.
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds bytes read from the stream.
    pub fn extend(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete message, or `None` until more bytes arrive.
    ///
    /// # Errors
    ///
    /// When a message is longer than [`MAX_MESSAGE`], is not JSON, or is a known type whose fields
    /// are wrong. The stream cannot be read past either.
    pub fn next_message(&mut self) -> Result<Option<Message>, Error> {
        let Some(len) = self.buf.get(..4) else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(len.try_into().expect("four bytes")) as usize;
        if len > MAX_MESSAGE {
            return Err(Error(format!(
                "a control message of {len} bytes is longer than {MAX_MESSAGE}"
            )));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let parsed = serde_json::from_slice(&self.buf[4..4 + len])
            .map_err(|e| Error(format!("a control message is not one this side reads: {e}")));
        self.buf.drain(..4 + len);
        parsed.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello() -> Message {
        Message::Hello {
            v: 1,
            min_v: None,
            agent: "db-1/4711".into(),
            databases: vec![Database {
                name: "shop".into(),
                server_version: "18.1".into(),
                role: ServerRole::Primary,
            }],
            token_logins: false,
            access_logins: false,
        }
    }

    #[test]
    fn writes_the_shape_the_design_shows() {
        let bytes = hello().encode();
        let len = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        assert_eq!(len, bytes.len() - 4);
        let json: serde_json::Value = serde_json::from_slice(&bytes[4..]).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": "hello",
                "v": 1,
                "agent": "db-1/4711",
                "databases": [{ "name": "shop", "server_version": "18.1", "role": "primary" }]
            })
        );
        let Message::Hello {
            v,
            min_v,
            agent,
            databases,
            ..
        } = hello()
        else {
            unreachable!()
        };
        let token = Message::Hello {
            v,
            min_v,
            agent,
            databases,
            token_logins: true,
            access_logins: true,
        };
        let json: serde_json::Value = serde_json::from_slice(&token.encode()[4..]).unwrap();
        assert_eq!(json["token_logins"], serde_json::json!(true));
        assert_eq!(json["access_logins"], serde_json::json!(true));
        let goaway: serde_json::Value = serde_json::from_slice(&Message::Goaway.encode()[4..]).unwrap();
        assert_eq!(goaway, serde_json::json!({ "type": "goaway" }));
    }

    #[test]
    fn reads_every_message_back_however_the_bytes_arrive() {
        let messages = vec![
            hello(),
            Message::Welcome {
                v: 1,
                proxies: vec!["10.0.1.7:9443".into()],
                address: Some("10.0.1.7:9443".into()),
            },
            Message::Refused { reason: "no".into() },
            Message::Update { databases: vec![] },
            Message::Proxies { proxies: vec![] },
            Message::Goaway,
            Message::Ping { id: 7 },
            Message::Pong { id: 7 },
            Message::CheckRoles {
                roles: vec!["alice".into()],
            },
            Message::Locked {
                roles: vec!["alice".into()],
            },
        ];
        let stream: Vec<u8> = messages.iter().flat_map(Message::encode).collect();
        for piece in [1, 3, 7, stream.len()] {
            let mut decoder = Decoder::new();
            let mut got = Vec::new();
            for chunk in stream.chunks(piece) {
                decoder.extend(chunk);
                while let Some(m) = decoder.next_message().unwrap() {
                    got.push(m);
                }
            }
            assert_eq!(got, messages, "in pieces of {piece}");
        }
    }

    /// A newer side may add fields and message types; this one reads past them.
    #[test]
    fn ignores_what_it_does_not_know() {
        let mut decoder = Decoder::new();
        for json in [
            r#"{"type":"ping","id":1,"later":true}"#,
            r#"{"type":"drain_database","name":"shop"}"#,
            // A welcome from a proxy older than the address field.
            r#"{"type":"welcome","v":1,"proxies":[]}"#,
        ] {
            decoder.extend(&(json.len() as u32).to_be_bytes());
            decoder.extend(json.as_bytes());
        }
        assert_eq!(decoder.next_message().unwrap(), Some(Message::Ping { id: 1 }));
        assert_eq!(decoder.next_message().unwrap(), Some(Message::Unknown));
        assert_eq!(
            decoder.next_message().unwrap(),
            Some(Message::Welcome {
                v: 1,
                proxies: vec![],
                address: None
            })
        );
        assert_eq!(decoder.next_message().unwrap(), None);
    }

    #[test]
    fn refuses_what_it_cannot_read() {
        let mut decoder = Decoder::new();
        decoder.extend(&((MAX_MESSAGE + 1) as u32).to_be_bytes());
        assert!(decoder.next_message().unwrap_err().0.contains("longer than"));

        for json in [r#"{"type":"ping"}"#, "not json", r#"{"id":1}"#] {
            let mut decoder = Decoder::new();
            decoder.extend(&(json.len() as u32).to_be_bytes());
            decoder.extend(json.as_bytes());
            assert!(decoder.next_message().is_err(), "{json}");
        }
    }
}
