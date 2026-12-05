//! The little of the PostgreSQL wire protocol the relay reads: the client's first message, the
//! boundaries between the server's messages, and whether a login succeeded.
//!
//! Nothing here buffers a whole message from the server. The relay forwards PostgreSQL's bytes as
//! they arrive and only keeps count of where each message ends, reading the 5-byte header of each
//! one (and the 4 bytes after it for an authentication message).

use std::fmt;

/// The longest first message PostgreSQL accepts, `MAX_STARTUP_PACKET_LENGTH` in its source.
pub const MAX_FIRST_MESSAGE: usize = 10_000;

const CANCEL_REQUEST: u32 = 80_877_102;
const SSL_REQUEST: u32 = 80_877_103;
const GSSENC_REQUEST: u32 = 80_877_104;

/// A violation of the protocol: the session cannot go on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError(pub &'static str);

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ProtocolError {}

/// What a client's first message asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstMessage {
    /// A `StartupMessage`: a login, with the role and database it names.
    Startup(Startup),
    /// A `CancelRequest`. Its secret key is its authorization, so it passes through untouched.
    Cancel,
    /// An `SSLRequest` or a `GSSENCRequest`. The relay declines both, as a server without them
    /// does, and the client goes on with a `StartupMessage`.
    EncryptionRequest,
}

/// The role and database a `StartupMessage` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Startup {
    /// The `user` parameter, empty when the message has none (PostgreSQL then refuses it).
    pub user: String,
    /// The `database` parameter, or the user when the message has none, as PostgreSQL does.
    pub database: String,
}

/// The length of the first message at the start of `buf`, once its 4-byte length has arrived.
///
/// # Errors
///
/// When the length is shorter than the 8 bytes every first message has, or longer than
/// [`MAX_FIRST_MESSAGE`].
pub fn first_message_len(buf: &[u8]) -> Result<Option<usize>, ProtocolError> {
    let Some(len) = buf.get(..4) else {
        return Ok(None);
    };
    let len = u32::from_be_bytes(len.try_into().expect("four bytes")) as usize;
    if !(8..=MAX_FIRST_MESSAGE).contains(&len) {
        return Err(ProtocolError("invalid startup message length"));
    }
    Ok(Some(len))
}

/// Reads a complete first message, length included.
///
/// # Errors
///
/// When the request code is not one PostgreSQL 3.x knows, or a `StartupMessage`'s parameters are
/// not terminated.
pub fn parse_first_message(msg: &[u8]) -> Result<FirstMessage, ProtocolError> {
    let code = u32::from_be_bytes(msg[4..8].try_into().expect("four bytes"));
    match code {
        CANCEL_REQUEST if msg.len() >= 16 => Ok(FirstMessage::Cancel),
        SSL_REQUEST | GSSENC_REQUEST if msg.len() == 8 => Ok(FirstMessage::EncryptionRequest),
        // Protocol 3.0 and every minor version after it, 3.2 being PostgreSQL 18's.
        _ if code >> 16 == 3 => parse_startup(&msg[8..]).map(FirstMessage::Startup),
        _ => Err(ProtocolError("unsupported startup message")),
    }
}

/// Reads the parameters of a `StartupMessage`: name and value pairs of C strings, and an empty
/// name after the last.
fn parse_startup(mut params: &[u8]) -> Result<Startup, ProtocolError> {
    let mut user = None;
    let mut database = None;
    loop {
        let name = c_string(&mut params)?;
        if name.is_empty() {
            break;
        }
        let value = c_string(&mut params)?;
        match name {
            b"user" => user = Some(String::from_utf8_lossy(value).into_owned()),
            b"database" => database = Some(String::from_utf8_lossy(value).into_owned()),
            _ => {}
        }
    }
    let user = user.unwrap_or_default();
    let database = database.filter(|d| !d.is_empty()).unwrap_or_else(|| user.clone());
    Ok(Startup { user, database })
}

/// Takes a C string off the front of `buf`, without its terminating zero.
fn c_string<'a>(buf: &mut &'a [u8]) -> Result<&'a [u8], ProtocolError> {
    let end = buf
        .iter()
        .position(|&b| b == 0)
        .ok_or(ProtocolError("unterminated startup parameter"))?;
    let s = &buf[..end];
    *buf = &buf[end + 1..];
    Ok(s)
}

/// The header of one of the server's messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The message type, `b'R'` for an authentication message and so on.
    pub kind: u8,
    /// The length that follows the type, itself included.
    pub len: u32,
    /// For an authentication message, the request code: 0 is `AuthenticationOk`.
    pub auth: Option<u32>,
}

/// Finds where each of the server's messages ends, across reads that split them anywhere.
#[derive(Debug, Default)]
pub struct Splitter {
    /// The header of the current message, and the auth code after it when it is an `R`.
    head: [u8; 9],
    /// How many bytes of `head` have arrived.
    filled: usize,
    /// How many bytes of `head` to read: 5, or 9 for an authentication message.
    want: usize,
    /// Whether `head` is complete and the rest of the message is being skipped.
    in_body: bool,
    /// The bytes of the current message still to come after `head`.
    left: usize,
}

impl Splitter {
    pub fn new() -> Self {
        Self {
            want: 5,
            ..Self::default()
        }
    }

    /// Reads `chunk` from `*pos` up to the end of the next message and returns that message's
    /// header, leaving `*pos` just after it. When no message ends in the rest of `chunk`, reads
    /// to its end, keeps what it has seen for the next chunk and returns `None`.
    ///
    /// # Errors
    ///
    /// When a message's length is shorter than the length field itself.
    pub fn next(&mut self, chunk: &[u8], pos: &mut usize) -> Result<Option<Header>, ProtocolError> {
        loop {
            if !self.in_body {
                let take = (self.want - self.filled).min(chunk.len() - *pos);
                self.head[self.filled..self.filled + take].copy_from_slice(&chunk[*pos..*pos + take]);
                self.filled += take;
                *pos += take;
                if self.filled < self.want {
                    return Ok(None);
                }
                if self.want == 5 {
                    let len = self.len();
                    if len < 4 {
                        return Err(ProtocolError("invalid message length from the server"));
                    }
                    if self.head[0] == b'R' && len >= 8 {
                        self.want = 9;
                        continue;
                    }
                }
                self.in_body = true;
                self.left = 1 + self.len() as usize - self.filled;
            }
            let take = self.left.min(chunk.len() - *pos);
            *pos += take;
            self.left -= take;
            if self.left > 0 {
                return Ok(None);
            }
            let header = Header {
                kind: self.head[0],
                len: self.len(),
                auth: (self.want == 9).then(|| u32::from_be_bytes(self.head[5..9].try_into().expect("four bytes"))),
            };
            self.filled = 0;
            self.want = 5;
            self.in_body = false;
            return Ok(Some(header));
        }
    }

    fn len(&self) -> u32 {
        u32::from_be_bytes(self.head[1..5].try_into().expect("four bytes"))
    }
}

/// How a login ended, as far as the server's messages tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Login {
    /// The first `ReadyForQuery` arrived: the session is open.
    Succeeded,
    /// An `ErrorResponse` arrived before it.
    Failed,
}

/// Decides the login from the server's messages after a `StartupMessage`: `Some` for the message
/// that settles it, `None` for every other.
///
/// `AuthenticationOk` does not settle it. PostgreSQL sends it once the password checks out and
/// only then looks at the rest: whether the database exists, whether the role may log in at all
/// (`NOLOGIN`, `VALID UNTIL`), connection limits. Any of these still ends the login with an
/// `ErrorResponse`, so only the first `ReadyForQuery` means the session is open.
pub fn login_outcome(header: &Header) -> Option<Login> {
    match header.kind {
        b'Z' => Some(Login::Succeeded),
        b'E' => Some(Login::Failed),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn startup(params: &[(&str, &str)], version: u32) -> Vec<u8> {
        let mut body = version.to_be_bytes().to_vec();
        for (k, v) in params {
            body.extend_from_slice(k.as_bytes());
            body.push(0);
            body.extend_from_slice(v.as_bytes());
            body.push(0);
        }
        body.push(0);
        let mut msg = ((body.len() + 4) as u32).to_be_bytes().to_vec();
        msg.extend(body);
        msg
    }

    fn message(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut msg = vec![kind];
        msg.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        msg.extend_from_slice(body);
        msg
    }

    #[test]
    fn reads_the_role_and_database_of_a_startup_message() {
        let msg = startup(
            &[("user", "alice"), ("database", "shop"), ("application_name", "x")],
            196_608,
        );
        assert_eq!(first_message_len(&msg), Ok(Some(msg.len())));
        assert_eq!(
            parse_first_message(&msg),
            Ok(FirstMessage::Startup(Startup {
                user: "alice".into(),
                database: "shop".into()
            }))
        );
    }

    #[test]
    fn takes_the_database_from_the_user_when_none_is_named() {
        // Protocol 3.2, as PostgreSQL 18 clients may ask for.
        let msg = startup(&[("user", "alice")], 196_610);
        let FirstMessage::Startup(s) = parse_first_message(&msg).unwrap() else {
            panic!("not a startup message");
        };
        assert_eq!(s.database, "alice");
    }

    #[test]
    fn knows_cancel_and_encryption_requests() {
        let mut cancel = 16u32.to_be_bytes().to_vec();
        cancel.extend_from_slice(&CANCEL_REQUEST.to_be_bytes());
        cancel.extend_from_slice(&[0; 8]);
        assert_eq!(parse_first_message(&cancel), Ok(FirstMessage::Cancel));
        for code in [SSL_REQUEST, GSSENC_REQUEST] {
            let mut msg = 8u32.to_be_bytes().to_vec();
            msg.extend_from_slice(&code.to_be_bytes());
            assert_eq!(parse_first_message(&msg), Ok(FirstMessage::EncryptionRequest));
        }
    }

    #[test]
    fn refuses_what_is_not_a_first_message() {
        assert_eq!(first_message_len(&[0, 0]), Ok(None));
        assert!(first_message_len(&4u32.to_be_bytes()).is_err());
        assert!(first_message_len(&20_000u32.to_be_bytes()).is_err());
        // Protocol 2.0.
        assert!(parse_first_message(&startup(&[("user", "a")], 131_072)).is_err());
        let mut unterminated = startup(&[("user", "a")], 196_608);
        unterminated.truncate(unterminated.len() - 2);
        assert!(parse_first_message(&unterminated).is_err());
    }

    #[test]
    fn splits_messages_however_the_reads_cut_them() {
        let mut stream = message(b'R', &10u32.to_be_bytes());
        stream.extend(message(b'R', &0u32.to_be_bytes()));
        stream.extend(message(b'S', b"server_version\x0018\x00"));
        stream.extend(message(b'Z', b"I"));
        stream.extend(message(b'1', b""));
        let expected = [
            (b'R', Some(10)),
            (b'R', Some(0)),
            (b'S', None),
            (b'Z', None),
            (b'1', None),
        ];

        // Every way of cutting the stream in two, then one byte at a time.
        let cuts: Vec<Vec<usize>> = (0..=stream.len())
            .map(|i| vec![i])
            .chain(std::iter::once((1..stream.len()).collect()))
            .collect();
        for cut in cuts {
            let mut splitter = Splitter::new();
            let mut got = Vec::new();
            let mut start = 0;
            for end in cut.into_iter().chain(std::iter::once(stream.len())) {
                let chunk = &stream[start..end];
                let mut pos = 0;
                while let Some(h) = splitter.next(chunk, &mut pos).unwrap() {
                    got.push((h.kind, h.auth, start + pos));
                }
                assert_eq!(pos, chunk.len());
                start = end;
            }
            let kinds: Vec<_> = got.iter().map(|&(k, a, _)| (k, a)).collect();
            assert_eq!(kinds, expected);
            // Each message is reported where it ends.
            assert_eq!(got[0].2, 9);
            assert_eq!(got.last().unwrap().2, stream.len());
        }
    }

    #[test]
    fn refuses_a_length_shorter_than_itself() {
        let mut pos = 0;
        assert!(Splitter::new().next(&[b'Z', 0, 0, 0, 3], &mut pos).is_err());
    }

    #[test]
    fn settles_the_login_on_ready_for_query_or_an_error() {
        let h = |kind, auth| Header { kind, len: 8, auth };
        assert_eq!(login_outcome(&h(b'R', Some(10))), None);
        assert_eq!(login_outcome(&h(b'R', Some(0))), None);
        assert_eq!(login_outcome(&h(b'S', None)), None);
        assert_eq!(login_outcome(&h(b'Z', None)), Some(Login::Succeeded));
        assert_eq!(login_outcome(&h(b'E', None)), Some(Login::Failed));
    }
}
