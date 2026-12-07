//! The little of the PostgreSQL wire protocol the relay reads: the client's first message, the
//! boundaries between the server's messages, and whether a login succeeded.
//!
//! Nothing here buffers a whole message from the server. The relay forwards PostgreSQL's bytes as
//! they arrive and only keeps count of where each message ends, reading the 5-byte header of each
//! one.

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
    /// A `CancelRequest`. Its secret key is its authorization, so it passes through untouched;
    /// the relay reads it only to know which server holds the backend.
    Cancel(BackendKey),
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

/// A backend's process id and secret key, as `BackendKeyData` hands them to a client at login and
/// a `CancelRequest` presents them. The key is 4 bytes up to protocol 3.1 and up to 256 from 3.2.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BackendKey {
    pub pid: u32,
    pub key: Vec<u8>,
}

impl BackendKey {
    /// Reads the body of a `BackendKeyData` message, or the part of a `CancelRequest` after its
    /// code: the process id, then the key. `None` when it is too short to hold both.
    pub fn parse(body: &[u8]) -> Option<Self> {
        if body.len() < 8 {
            return None;
        }
        Some(Self {
            pid: u32::from_be_bytes(body[..4].try_into().expect("four bytes")),
            key: body[4..].to_vec(),
        })
    }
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
        CANCEL_REQUEST if msg.len() >= 16 => Ok(FirstMessage::Cancel(
            BackendKey::parse(&msg[8..]).expect("at least eight bytes after the code"),
        )),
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
}

/// Finds where each of the server's messages ends, across reads that split them anywhere.
#[derive(Debug, Default)]
pub struct Splitter {
    /// The header of the current message.
    head: [u8; 5],
    /// How many bytes of `head` have arrived.
    filled: usize,
    /// Whether `head` is complete and the rest of the message is being skipped.
    in_body: bool,
    /// The bytes of the current message still to come after `head`.
    left: usize,
    /// The message type whose bodies are kept, if any.
    capture: Option<u8>,
    /// The body of the last message of type `capture`, as far as it has arrived.
    body: Vec<u8>,
}

/// The most of a captured body that is kept. `BackendKeyData` is at most 260 bytes.
const MAX_CAPTURE: usize = 512;

impl Splitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// A splitter that also keeps the body of each message of type `kind`, for [`Self::body`].
    pub fn capturing(kind: u8) -> Self {
        Self {
            capture: Some(kind),
            ..Self::default()
        }
    }

    /// The body of the message [`Self::next`] last returned, when it was of the type this splitter
    /// captures. Up to 512 bytes of it.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// Whether the next byte is the first of a message: where the relay may put one of its own.
    pub fn at_boundary(&self) -> bool {
        self.filled == 0 && !self.in_body
    }

    /// Reads `chunk` from `*pos` up to the end of the next message and returns that message's
    /// header, leaving `*pos` just after it. When no message ends in the rest of `chunk`, reads
    /// to its end, keeps what it has seen for the next chunk and returns `None`.
    ///
    /// # Errors
    ///
    /// When a message's length is shorter than the length field itself.
    pub fn next(&mut self, chunk: &[u8], pos: &mut usize) -> Result<Option<Header>, ProtocolError> {
        if !self.in_body {
            let take = (5 - self.filled).min(chunk.len() - *pos);
            self.head[self.filled..self.filled + take].copy_from_slice(&chunk[*pos..*pos + take]);
            self.filled += take;
            *pos += take;
            if self.filled < 5 {
                return Ok(None);
            }
            if self.len() < 4 {
                return Err(ProtocolError("invalid message length from the server"));
            }
            self.in_body = true;
            self.left = self.len() as usize - 4;
            self.body.clear();
        }
        let take = self.left.min(chunk.len() - *pos);
        if self.capture == Some(self.head[0]) {
            let keep = take.min(MAX_CAPTURE - self.body.len());
            self.body.extend_from_slice(&chunk[*pos..*pos + keep]);
        }
        *pos += take;
        self.left -= take;
        if self.left > 0 {
            return Ok(None);
        }
        self.filled = 0;
        self.in_body = false;
        Ok(Some(Header {
            kind: self.head[0],
            len: self.len(),
        }))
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

/// Decides the login from the type of each of the server's messages after a `StartupMessage`:
/// `Some` for the message that settles it, `None` for every other.
///
/// `AuthenticationOk` does not settle it. PostgreSQL sends it once the password checks out and
/// only then looks at the rest: whether the database exists, whether the role may log in at all
/// (`NOLOGIN`, `VALID UNTIL`), connection limits. Any of these still ends the login with an
/// `ErrorResponse`, so only the first `ReadyForQuery` means the session is open.
pub fn login_outcome(kind: u8) -> Option<Login> {
    match kind {
        b'Z' => Some(Login::Succeeded),
        b'E' => Some(Login::Failed),
        _ => None,
    }
}

/// What the server's first answer to a `StartupMessage` says about the password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstAuthentication {
    /// `AuthenticationOk` came before any request for a password or other credential: the
    /// server trusts the connection.
    Passwordless,
    /// The server asked for SASL authentication: SCRAM, or `OAUTHBEARER`. Neither shows the
    /// password to whoever relays the exchange.
    Sasl,
    /// The server asked for another credential, by its authentication code: 3 for the password in
    /// cleartext, 5 for an MD5 hash of it, 7 for GSSAPI, 9 for SSPI.
    Other(u32),
    /// The server refused the login with an `ErrorResponse`.
    Refused,
}

/// Reads `buf`, the server's bytes after a `StartupMessage`, up to its first authentication
/// message or `ErrorResponse`. `None` while that message has not arrived far enough to tell. A
/// `NegotiateProtocolVersion` may come first; it is passed over.
///
/// # Errors
///
/// When a message's length is shorter than the protocol allows.
pub fn first_authentication(buf: &[u8]) -> Result<Option<FirstAuthentication>, ProtocolError> {
    let mut pos = 0;
    loop {
        let Some(head) = buf.get(pos..pos + 5) else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(head[1..5].try_into().expect("four bytes")) as usize;
        match head[0] {
            b'R' => {
                if len < 8 {
                    return Err(ProtocolError("an authentication message too short for its code"));
                }
                let Some(code) = buf.get(pos + 5..pos + 9) else {
                    return Ok(None);
                };
                return Ok(Some(match u32::from_be_bytes(code.try_into().expect("four bytes")) {
                    0 => FirstAuthentication::Passwordless,
                    10 => FirstAuthentication::Sasl,
                    other => FirstAuthentication::Other(other),
                }));
            }
            b'E' => return Ok(Some(FirstAuthentication::Refused)),
            _ if len < 4 => return Err(ProtocolError("a message length below 4")),
            _ => pos += 1 + len,
        }
    }
}

/// The `StartupMessage` parameter that carries a token login's ticket from the proxy to the agent.
/// The agent takes it out before the message reaches PostgreSQL.
pub const TICKET_PARAMETER: &str = "postgrejs.ticket";

/// The `StartupMessage` parameter that names a token login's session beside its ticket, for the
/// validator's `authn_id`. The agent takes it out with the ticket.
pub const SESSION_PARAMETER: &str = "postgrejs.session";

/// The `StartupMessage` parameter a proxy adds beside a ticket when the login presented an access
/// token: the agent then checks that the role is not one an access token may not become. The
/// agent takes it out with the ticket.
pub const ACCESS_LOGIN_PARAMETER: &str = "postgrejs.access_login";

/// The ticket a proxy put in a `StartupMessage`, the session it belongs to, and the message as
/// PostgreSQL is to see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticketed {
    pub ticket: String,
    pub session: String,
    /// Whether the proxy marked the login with [`ACCESS_LOGIN_PARAMETER`].
    pub access_login: bool,
    /// The role and database the message names.
    pub startup: Startup,
    /// The message without the proxy's parameters, its length rewritten.
    pub message: Vec<u8>,
}

/// `msg`, a complete `StartupMessage`, with [`TICKET_PARAMETER`] and [`SESSION_PARAMETER`] added
/// before its terminating zero.
///
/// # Errors
///
/// When the message would grow past [`MAX_FIRST_MESSAGE`].
pub fn with_ticket(msg: &[u8], ticket: &str, session: &str) -> Result<Vec<u8>, ProtocolError> {
    with_parameters(msg, &[(TICKET_PARAMETER, ticket), (SESSION_PARAMETER, session)])
}

/// `msg`, a complete `StartupMessage`, with [`ACCESS_LOGIN_PARAMETER`] added before its
/// terminating zero.
///
/// # Errors
///
/// When the message would grow past [`MAX_FIRST_MESSAGE`].
pub fn as_access_login(msg: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    with_parameters(msg, &[(ACCESS_LOGIN_PARAMETER, "1")])
}

fn with_parameters(msg: &[u8], params: &[(&str, &str)]) -> Result<Vec<u8>, ProtocolError> {
    let mut out = msg[..msg.len() - 1].to_vec();
    for (name, value) in params {
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.extend_from_slice(value.as_bytes());
        out.push(0);
    }
    out.push(0);
    if out.len() > MAX_FIRST_MESSAGE {
        return Err(ProtocolError("a startup message too long for its ticket"));
    }
    let len = (out.len() as u32).to_be_bytes();
    out[..4].copy_from_slice(&len);
    Ok(out)
}

/// Takes the ticket out of `msg`, a complete first message. `None` when it is not a
/// `StartupMessage` or carries no ticket: it then goes to the server as it is.
///
/// # Errors
///
/// When a `StartupMessage`'s parameters are not terminated, or it has a ticket and no session.
pub fn take_ticket(msg: &[u8]) -> Result<Option<Ticketed>, ProtocolError> {
    let Ok(FirstMessage::Startup(startup)) = parse_first_message(msg) else {
        return Ok(None);
    };
    let mut params = &msg[8..];
    let mut kept = msg[..8].to_vec();
    let (mut ticket, mut session, mut access_login) = (None, None, false);
    loop {
        let name = c_string(&mut params)?;
        if name.is_empty() {
            break;
        }
        let value = c_string(&mut params)?;
        if name == TICKET_PARAMETER.as_bytes() {
            ticket = Some(String::from_utf8_lossy(value).into_owned());
        } else if name == SESSION_PARAMETER.as_bytes() {
            session = Some(String::from_utf8_lossy(value).into_owned());
        } else if name == ACCESS_LOGIN_PARAMETER.as_bytes() {
            access_login = true;
        } else {
            kept.extend_from_slice(name);
            kept.push(0);
            kept.extend_from_slice(value);
            kept.push(0);
        }
    }
    let Some(ticket) = ticket else {
        return Ok(None);
    };
    let session = session.ok_or(ProtocolError("a ticket without its session"))?;
    kept.push(0);
    let len = (kept.len() as u32).to_be_bytes();
    kept[..4].copy_from_slice(&len);
    Ok(Some(Ticketed {
        ticket,
        session,
        access_login,
        startup,
        message: kept,
    }))
}

/// The `StartupMessage` parameter a client logs in with an access token through, in place of a
/// password. The proxy takes it out before the message goes anywhere.
pub const ACCESS_TOKEN_PARAMETER: &str = "postgrejs.access_token";

/// The access token in `msg`, a complete `StartupMessage`, and the message without it, its length
/// rewritten. `None` when it is not a `StartupMessage` or has no such parameter.
///
/// # Errors
///
/// When a `StartupMessage`'s parameters are not terminated.
pub fn take_access_token(msg: &[u8]) -> Result<Option<(String, Vec<u8>)>, ProtocolError> {
    let Ok(FirstMessage::Startup(_)) = parse_first_message(msg) else {
        return Ok(None);
    };
    let mut token = None;
    let kept = rebuild(msg, |name, value| {
        if name == ACCESS_TOKEN_PARAMETER.as_bytes() {
            token = Some(String::from_utf8_lossy(value).into_owned());
            None
        } else {
            Some(value.to_vec())
        }
    })?;
    Ok(token.map(|t| (t, kept)))
}

/// `msg`, a complete `StartupMessage`, with its `user` parameter set to `user`, added when it has
/// none.
///
/// # Errors
///
/// When `user` holds a NUL, which would end the parameter early and start another, when the
/// parameters are not terminated, or when the message would grow past [`MAX_FIRST_MESSAGE`].
pub fn with_user(msg: &[u8], user: &str) -> Result<Vec<u8>, ProtocolError> {
    if user.contains('\0') {
        return Err(ProtocolError("a role name holding a NUL"));
    }
    let mut found = false;
    let mut out = rebuild(msg, |name, value| {
        if name == b"user" {
            found = true;
            Some(user.as_bytes().to_vec())
        } else {
            Some(value.to_vec())
        }
    })?;
    if !found {
        out.pop();
        out.extend_from_slice(b"user\0");
        out.extend_from_slice(user.as_bytes());
        out.extend_from_slice(b"\0\0");
    }
    if out.len() > MAX_FIRST_MESSAGE {
        return Err(ProtocolError("a startup message too long for its role"));
    }
    let len = (out.len() as u32).to_be_bytes();
    out[..4].copy_from_slice(&len);
    Ok(out)
}

/// `msg`, a complete `StartupMessage`, with each parameter's value replaced by what `map` returns
/// for it, or left out where it returns `None`; its length rewritten.
fn rebuild(msg: &[u8], mut map: impl FnMut(&[u8], &[u8]) -> Option<Vec<u8>>) -> Result<Vec<u8>, ProtocolError> {
    let mut params = &msg[8..];
    let mut out = msg[..8].to_vec();
    loop {
        let name = c_string(&mut params)?;
        if name.is_empty() {
            break;
        }
        let value = c_string(&mut params)?;
        if let Some(value) = map(name, value) {
            out.extend_from_slice(name);
            out.push(0);
            out.extend_from_slice(&value);
            out.push(0);
        }
    }
    out.push(0);
    let len = (out.len() as u32).to_be_bytes();
    out[..4].copy_from_slice(&len);
    Ok(out)
}

/// Whether `msg`, a complete first message, is a `StartupMessage` that names
/// [`TICKET_PARAMETER`], [`SESSION_PARAMETER`] or [`ACCESS_LOGIN_PARAMETER`]. Only a proxy may put them there: a client that
/// sends one is trying to pick its own ticket.
pub fn names_a_ticket(msg: &[u8]) -> bool {
    let Ok(FirstMessage::Startup(_)) = parse_first_message(msg) else {
        return false;
    };
    let mut params = &msg[8..];
    while let Ok(name) = c_string(&mut params) {
        if name.is_empty() {
            break;
        }
        if [TICKET_PARAMETER, SESSION_PARAMETER, ACCESS_LOGIN_PARAMETER]
            .iter()
            .any(|p| name == p.as_bytes())
        {
            return true;
        }
        if c_string(&mut params).is_err() {
            break;
        }
    }
    false
}

/// The SASL mechanism PostgreSQL 18's `oauth` method asks for.
pub const OAUTHBEARER: &str = "OAUTHBEARER";

/// Reads `buf`, the server's bytes after a `StartupMessage`, up to its first authentication
/// message or `ErrorResponse`, and tells whether that message is an `AuthenticationSASL` that
/// offers [`OAUTHBEARER`]. `None` while that message has not arrived whole. A
/// `NegotiateProtocolVersion` may come first; it is passed over.
///
/// # Errors
///
/// When a message's length is shorter than the protocol allows.
pub fn offers_oauth(buf: &[u8]) -> Result<Option<bool>, ProtocolError> {
    let mut pos = 0;
    loop {
        let Some(head) = buf.get(pos..pos + 5) else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(head[1..5].try_into().expect("four bytes")) as usize;
        if len < 4 {
            return Err(ProtocolError("a message length below 4"));
        }
        match head[0] {
            b'R' => {
                let Some(body) = buf.get(pos + 5..pos + 1 + len) else {
                    return Ok(None);
                };
                if body.len() < 4 {
                    return Err(ProtocolError("an authentication message too short for its code"));
                }
                if body[..4] != 10u32.to_be_bytes() {
                    return Ok(Some(false));
                }
                let offered = body[4..]
                    .split(|&b| b == 0)
                    .take_while(|name| !name.is_empty())
                    .any(|name| name == OAUTHBEARER.as_bytes());
                return Ok(Some(offered));
            }
            b'E' => return Ok(Some(false)),
            _ => pos += 1 + len,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_a_server_that_asks_for_a_password_from_one_that_does_not() {
        let ok = message(b'R', &0u32.to_be_bytes());
        let sasl = message(b'R', b"\0\0\0\x0aSCRAM-SHA-256\0\0");
        let md5 = message(b'R', b"\0\0\0\x05salt");
        let cleartext = message(b'R', &3u32.to_be_bytes());
        let error = message(b'E', b"SFATAL\0\0");
        let negotiate = message(b'v', &[0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(first_authentication(&ok), Ok(Some(FirstAuthentication::Passwordless)));
        assert_eq!(first_authentication(&sasl), Ok(Some(FirstAuthentication::Sasl)));
        assert_eq!(first_authentication(&md5), Ok(Some(FirstAuthentication::Other(5))));
        assert_eq!(
            first_authentication(&cleartext),
            Ok(Some(FirstAuthentication::Other(3)))
        );
        assert_eq!(first_authentication(&error[..1]), Ok(None));
        assert_eq!(
            first_authentication(&error[..5]),
            Ok(Some(FirstAuthentication::Refused))
        );
        // The code decides, so it has to have arrived.
        assert_eq!(first_authentication(&ok[..8]), Ok(None));
        assert_eq!(first_authentication(&[]), Ok(None));
        let after = [negotiate.clone(), ok.clone()].concat();
        assert_eq!(
            first_authentication(&after),
            Ok(Some(FirstAuthentication::Passwordless))
        );
        assert_eq!(first_authentication(&after[..negotiate.len() + 3]), Ok(None));
        assert_eq!(first_authentication(&negotiate), Ok(None));
        assert!(first_authentication(&[b'R', 0, 0, 0, 4]).is_err());
        assert!(first_authentication(&[b'v', 0, 0, 0, 3]).is_err());
    }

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
        cancel.extend_from_slice(&[0, 0, 1, 2, 9, 8, 7, 6]);
        assert_eq!(
            parse_first_message(&cancel),
            Ok(FirstMessage::Cancel(BackendKey {
                pid: 258,
                key: vec![9, 8, 7, 6]
            }))
        );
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
        let expected = *b"RRSZ1";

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
                    got.push((h.kind, start + pos));
                    assert!(splitter.at_boundary());
                }
                assert_eq!(pos, chunk.len());
                start = end;
            }
            let kinds: Vec<_> = got.iter().map(|&(k, _)| k).collect();
            assert_eq!(kinds, expected);
            // Each message is reported where it ends.
            assert_eq!(got[0].1, 9);
            assert_eq!(got.last().unwrap().1, stream.len());
        }
    }

    #[test]
    fn keeps_the_body_of_the_captured_type_across_reads() {
        let mut stream = message(b'S', b"a\x00b\x00");
        stream.extend(message(b'K', &[0, 0, 0, 7, 1, 2, 3, 4]));
        stream.extend(message(b'Z', b"I"));
        for cut in 0..=stream.len() {
            let mut splitter = Splitter::capturing(b'K');
            let mut key = None;
            for chunk in [&stream[..cut], &stream[cut..]] {
                let mut pos = 0;
                while let Some(h) = splitter.next(chunk, &mut pos).unwrap() {
                    if h.kind == b'K' {
                        key = BackendKey::parse(splitter.body());
                    }
                }
            }
            assert_eq!(
                key,
                Some(BackendKey {
                    pid: 7,
                    key: vec![1, 2, 3, 4]
                }),
                "cut at {cut}"
            );
        }
        assert_eq!(BackendKey::parse(&[0; 7]), None);
    }

    #[test]
    fn refuses_a_length_shorter_than_itself() {
        let mut pos = 0;
        assert!(Splitter::new().next(&[b'Z', 0, 0, 0, 3], &mut pos).is_err());
    }

    #[test]
    fn settles_the_login_on_ready_for_query_or_an_error() {
        for kind in *b"RSKN" {
            assert_eq!(login_outcome(kind), None);
        }
        assert_eq!(login_outcome(b'Z'), Some(Login::Succeeded));
        assert_eq!(login_outcome(b'E'), Some(Login::Failed));
    }

    #[test]
    fn adds_and_takes_a_ticket() {
        let plain = startup(&[("user", "alice"), ("database", "shop")], 196_608);
        let ticketed = with_ticket(&plain, "t1ck3t", "8f0c").unwrap();
        let FirstMessage::Startup(s) = parse_first_message(&ticketed).unwrap() else {
            panic!("not a startup message");
        };
        assert_eq!((s.user.as_str(), s.database.as_str()), ("alice", "shop"));
        assert_eq!(
            take_ticket(&ticketed),
            Ok(Some(Ticketed {
                ticket: "t1ck3t".into(),
                session: "8f0c".into(),
                access_login: false,
                startup: s.clone(),
                message: plain.clone(),
            }))
        );
        let marked = as_access_login(&ticketed).unwrap();
        let taken = take_ticket(&marked).unwrap().unwrap();
        assert!(taken.access_login);
        assert_eq!(taken.message, plain);
        assert!(names_a_ticket(&startup(
            &[("user", "alice"), (ACCESS_LOGIN_PARAMETER, "1")],
            196_608
        )));
        assert_eq!(take_ticket(&plain), Ok(None));
        let mut cancel = 16u32.to_be_bytes().to_vec();
        cancel.extend_from_slice(&CANCEL_REQUEST.to_be_bytes());
        cancel.extend_from_slice(&[0; 8]);
        assert_eq!(take_ticket(&cancel), Ok(None));
        let alone = startup(&[("user", "alice"), (TICKET_PARAMETER, "t")], 196_608);
        assert!(take_ticket(&alone).is_err());
        assert!(names_a_ticket(&ticketed));
        assert!(names_a_ticket(&alone));
        assert!(names_a_ticket(&startup(
            &[("user", "alice"), (SESSION_PARAMETER, "s")],
            196_608
        )));
        assert!(!names_a_ticket(&plain));
        assert!(!names_a_ticket(&cancel));
        let long = startup(&[("user", "alice"), ("options", &"x".repeat(9_960))], 196_608);
        assert!(with_ticket(&long, "t1ck3t", "8f0c").is_err());
    }

    #[test]
    fn tells_a_server_that_offers_oauth() {
        let oauth = message(b'R', b"\0\0\0\x0aOAUTHBEARER\0\0");
        let both = message(b'R', b"\0\0\0\x0aSCRAM-SHA-256\0OAUTHBEARER\0\0");
        let scram = message(b'R', b"\0\0\0\x0aSCRAM-SHA-256\0\0");
        let ok = message(b'R', &0u32.to_be_bytes());
        let error = message(b'E', b"SFATAL\0\0");
        let negotiate = message(b'v', &[0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(offers_oauth(&oauth), Ok(Some(true)));
        assert_eq!(offers_oauth(&both), Ok(Some(true)));
        assert_eq!(offers_oauth(&[negotiate, oauth.clone()].concat()), Ok(Some(true)));
        assert_eq!(offers_oauth(&scram), Ok(Some(false)));
        assert_eq!(offers_oauth(&ok), Ok(Some(false)));
        assert_eq!(offers_oauth(&error), Ok(Some(false)));
        // The whole list has to have arrived.
        assert_eq!(offers_oauth(&oauth[..oauth.len() - 1]), Ok(None));
        assert_eq!(offers_oauth(&[]), Ok(None));
        assert!(offers_oauth(&[b'R', 0, 0, 0, 3]).is_err());
        assert!(offers_oauth(&[b'R', 0, 0, 0, 4]).is_err());
    }

    #[test]
    fn takes_the_access_token_out_and_fills_in_the_role() {
        let v = 196_608;
        let msg = startup(
            &[
                ("database", "shop"),
                (ACCESS_TOKEN_PARAMETER, "pgat_x"),
                ("application_name", "a"),
            ],
            v,
        );
        let (token, rest) = take_access_token(&msg).unwrap().unwrap();
        assert_eq!(token, "pgat_x");
        assert_eq!(rest, startup(&[("database", "shop"), ("application_name", "a")], v));
        assert_eq!(first_message_len(&rest), Ok(Some(rest.len())));
        assert_eq!(
            with_user(&rest, "kiosk").unwrap(),
            startup(&[("database", "shop"), ("application_name", "a"), ("user", "kiosk")], v)
        );
        let named = startup(&[("user", ""), ("database", "shop")], v);
        assert_eq!(
            with_user(&named, "kiosk").unwrap(),
            startup(&[("user", "kiosk"), ("database", "shop")], v)
        );
        assert_eq!(take_access_token(&named), Ok(None));
        let cancel = [&16u32.to_be_bytes()[..], &CANCEL_REQUEST.to_be_bytes(), &[0; 8]].concat();
        assert_eq!(take_access_token(&cancel), Ok(None));
        let long = startup(&[("database", "shop")], v);
        assert!(with_user(&long, &"x".repeat(MAX_FIRST_MESSAGE)).is_err());
        assert!(with_user(&long, "kiosk\0database\0hr").is_err());
    }
}
