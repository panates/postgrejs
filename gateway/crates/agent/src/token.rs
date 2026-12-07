//! Token logins on the agent's side: the tickets the proxies send in a `StartupMessage`, and the
//! Unix socket the PostgreSQL validator module asks about them. Design:
//! docs/decisions/gateway.md, "Token logins on PostgreSQL 18".
//!
//! The validator connects once per login and sends three fields, each ended by a zero byte: the
//! ticket, the role and the database. The agent answers with two, `ok` and the `authn_id`, or
//! `no` and the reason, and closes the connection. No name PostgreSQL accepts can hold a zero
//! byte, so the module needs no escaping, and C reads the fields with `strlen`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// How long a ticket waits for the validator to ask about it.
pub const TICKET_LIFETIME: Duration = Duration::from_secs(30);

/// How long the validator has to send its question.
pub const QUESTION_TIMEOUT: Duration = Duration::from_secs(2);

/// The longest question the agent reads: a ticket and two names PostgreSQL limits to 63 bytes
/// each, with room to spare.
pub const MAX_QUESTION: usize = 1024;

/// What a ticket was issued for.
#[derive(Debug, Clone)]
struct Issued {
    role: String,
    database: String,
    session: String,
    expires: Instant,
}

/// Where the agent keeps the tickets the proxies send, until the validator asks about them or
/// they expire. The standalone agent keeps them in [`Tickets`], and the validator module asks for
/// them over a socket. The extension keeps them in shared memory, where the validator reads them
/// itself.
pub trait TicketStore: Send + Sync {
    /// Keeps `ticket` for a login as `role` to `database` in `session`, for
    /// [`TICKET_LIFETIME`].
    fn insert(&self, ticket: String, role: String, database: String, session: String);

    /// Uses `ticket` up, and returns the `authn_id` of its session when it was issued for `role`
    /// and `database` and has not expired.
    ///
    /// # Errors
    ///
    /// Why the ticket does not let the login in, for the validator to log.
    fn take(&self, ticket: &str, role: &str, database: &str) -> Result<String, &'static str>;

    /// How many tickets are waiting.
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The standalone agent's tickets, in its own memory.
#[derive(Debug, Default)]
pub struct Tickets {
    issued: Mutex<HashMap<String, Issued>>,
}

impl Tickets {
    pub fn new() -> Self {
        Self::default()
    }
}

impl TicketStore for Tickets {
    /// Tickets that have expired are dropped on the way.
    fn insert(&self, ticket: String, role: String, database: String, session: String) {
        let now = Instant::now();
        let mut issued = self.issued.lock().expect("not poisoned");
        issued.retain(|_, i| i.expires > now);
        issued.insert(
            ticket,
            Issued {
                role,
                database,
                session,
                expires: now + TICKET_LIFETIME,
            },
        );
    }

    fn take(&self, ticket: &str, role: &str, database: &str) -> Result<String, &'static str> {
        let issued = self
            .issued
            .lock()
            .expect("not poisoned")
            .remove(ticket)
            .ok_or("the agent knows no such ticket")?;
        if issued.expires <= Instant::now() {
            return Err("the ticket has expired");
        }
        if issued.role != role || issued.database != database {
            return Err("the ticket is for another role or database");
        }
        Ok(format!("postgrejs-gateway:{}", issued.session))
    }

    fn len(&self) -> usize {
        self.issued.lock().expect("not poisoned").len()
    }
}

/// The answer to a question of `MAX_QUESTION` bytes or fewer, `question` being what has arrived:
/// `None` until the three fields have.
pub fn answer(tickets: &dyn TicketStore, question: &[u8]) -> Option<Vec<u8>> {
    let mut fields = question.split(|&b| b == 0);
    let (ticket, role, database) = (fields.next()?, fields.next()?, fields.next()?);
    // A third zero byte ends the database: only then has the question arrived whole.
    fields.next()?;
    let text = |field: &[u8]| String::from_utf8_lossy(field).into_owned();
    let (word, detail) = match tickets.take(&text(ticket), &text(role), &text(database)) {
        Ok(authn_id) => ("ok", authn_id),
        Err(why) => ("no", why.to_string()),
    };
    let mut out = Vec::with_capacity(word.len() + detail.len() + 2);
    out.extend_from_slice(word.as_bytes());
    out.push(0);
    out.extend_from_slice(detail.as_bytes());
    out.push(0);
    Some(out)
}

#[cfg(unix)]
pub use unix::{ValidatorSocket, bind};

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::Arc;

    use postgrejs_gateway_core::event;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};

    use super::{MAX_QUESTION, QUESTION_TIMEOUT, TicketStore, answer};
    use crate::config::Validator;

    /// The validator's socket, bound and not yet served.
    #[derive(Debug)]
    pub struct ValidatorSocket {
        listener: UnixListener,
        /// The user ids it answers: the agent's own, and the one in the settings.
        allowed: Vec<u32>,
        path: String,
    }

    /// Binds the socket `validator` names, replacing a socket a stopped agent left behind, and
    /// sets its mode and group.
    ///
    /// # Errors
    ///
    /// When something other than a socket is in the way, or the socket cannot be made or given
    /// its group.
    pub fn bind(validator: &Validator) -> Result<ValidatorSocket, String> {
        let path = &validator.socket;
        let shown = path.display().to_string();
        let fail = |what: &str, e: io::Error| format!("{what} the validator socket {shown}: {e}");
        match std::fs::symlink_metadata(path) {
            Ok(meta) if std::os::unix::fs::FileTypeExt::is_socket(&meta.file_type()) => {
                std::fs::remove_file(path).map_err(|e| fail("cannot replace", e))?;
            }
            Ok(_) => {
                return Err(format!(
                    "{shown} is in the way of the validator socket: it is not a socket"
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(fail("cannot reach", e)),
        }
        let listener = UnixListener::bind(path).map_err(|e| fail("cannot make", e))?;
        let mode = if validator.group.is_some() { 0o660 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| fail("cannot set the mode of", e))?;
        if let Some(gid) = validator.group {
            std::os::unix::fs::chown(path, None, Some(gid))
                .map_err(|e| fail(&format!("cannot give group {gid} to"), e))?;
        }
        let own = std::fs::metadata(path).map_err(|e| fail("cannot read", e))?.uid();
        let mut allowed = vec![own];
        allowed.extend(validator.uid.filter(|&uid| uid != own));
        Ok(ValidatorSocket {
            listener,
            allowed,
            path: shown,
        })
    }

    impl ValidatorSocket {
        /// Answers the validator module's questions for as long as the agent runs.
        pub async fn serve(self, tickets: Arc<dyn TicketStore>) {
            event!(Info, "validator_listening", { socket: self.path.clone() }, "listening for the validator at {}", self.path);
            let allowed = Arc::new(self.allowed);
            loop {
                match self.listener.accept().await {
                    Ok((stream, _)) => {
                        tokio::spawn(question(stream, tickets.clone(), allowed.clone()));
                    }
                    Err(e) => {
                        event!(Error, "validator_accept_failed", { error: e.to_string() }, "cannot accept a validator connection: {e}");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }

    /// Reads one question and answers it, from a user `allowed` only.
    async fn question(mut stream: UnixStream, tickets: Arc<dyn TicketStore>, allowed: Arc<Vec<u32>>) {
        let uid = match stream.peer_cred() {
            Ok(cred) => cred.uid(),
            Err(e) => {
                event!(Warn, "validator_refused", { error: e.to_string() }, "refused a validator connection whose user cannot be read: {e}");
                return;
            }
        };
        if !allowed.contains(&uid) {
            event!(
                Warn, "validator_refused", { uid: uid },
                "refused a validator connection from user id {uid}, which is neither the agent's nor [validator] uid"
            );
            return;
        }
        let read = async {
            let mut question = Vec::new();
            let mut buf = [0u8; 256];
            loop {
                if let Some(reply) = answer(tickets.as_ref(), &question) {
                    return Ok(reply);
                }
                if question.len() > MAX_QUESTION {
                    return Err("a question longer than any ticket and names".to_string());
                }
                match stream.read(&mut buf).await {
                    Ok(0) => return Err("the validator hung up before it asked".to_string()),
                    Ok(n) => question.extend_from_slice(&buf[..n]),
                    Err(e) => return Err(e.to_string()),
                }
            }
        };
        let reply = match tokio::time::timeout(QUESTION_TIMEOUT, read).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(why)) => {
                event!(Warn, "validator_question_failed", { error: why.clone() }, "cannot read the validator's question: {why}");
                return;
            }
            Err(_) => {
                event!(Warn, "validator_question_failed", { error: "timeout" }, "the validator did not ask within {QUESTION_TIMEOUT:?}");
                return;
            }
        };
        let _ = stream.write_all(&reply).await;
        let _ = stream.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(ticket: &str, role: &str, database: &str) -> Vec<u8> {
        [ticket, role, database]
            .iter()
            .flat_map(|f| [f.as_bytes(), b"\0"].concat())
            .collect()
    }

    #[tokio::test]
    async fn takes_a_ticket_once_for_its_role_and_database() {
        let tickets = Tickets::new();
        tickets.insert("t1".into(), "alice".into(), "shop".into(), "8f0c".into());
        tickets.insert("t2".into(), "alice".into(), "shop".into(), "8f0c".into());
        assert_eq!(tickets.len(), 2);
        assert_eq!(tickets.take("t1", "alice", "shop"), Ok("postgrejs-gateway:8f0c".into()));
        assert_eq!(
            tickets.take("t1", "alice", "shop"),
            Err("the agent knows no such ticket")
        );
        // A ticket presented for the wrong login is used up all the same.
        assert_eq!(
            tickets.take("t2", "bob", "shop"),
            Err("the ticket is for another role or database")
        );
        assert!(tickets.is_empty());
        tickets.insert("t3".into(), "alice".into(), "shop".into(), "8f0c".into());
        assert_eq!(
            tickets.take("t3", "alice", "hr"),
            Err("the ticket is for another role or database")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn lets_a_ticket_expire() {
        let tickets = Tickets::new();
        tickets.insert("old".into(), "alice".into(), "shop".into(), "8f0c".into());
        tokio::time::advance(TICKET_LIFETIME).await;
        assert_eq!(tickets.take("old", "alice", "shop"), Err("the ticket has expired"));
        tickets.insert("old".into(), "alice".into(), "shop".into(), "8f0c".into());
        tokio::time::advance(TICKET_LIFETIME).await;
        // The next ticket sweeps the expired one away.
        tickets.insert("new".into(), "alice".into(), "shop".into(), "8f0c".into());
        assert_eq!(tickets.len(), 1);
    }

    #[tokio::test]
    async fn answers_a_question_once_it_has_arrived_whole() {
        let tickets = Tickets::new();
        tickets.insert("t1".into(), "alice".into(), "shop".into(), "8f0c".into());
        let question = ask("t1", "alice", "shop");
        for cut in 0..question.len() {
            assert_eq!(answer(&tickets, &question[..cut]), None, "{cut}");
        }
        assert_eq!(
            answer(&tickets, &question),
            Some(b"ok\0postgrejs-gateway:8f0c\0".to_vec())
        );
        assert_eq!(
            answer(&tickets, &question),
            Some(b"no\0the agent knows no such ticket\0".to_vec())
        );
    }
}
