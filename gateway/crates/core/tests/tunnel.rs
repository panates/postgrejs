//! The agents' listener against a fake agent: a WebSocket with yamux inside, driven by hand, so
//! the tests decide what the agent registers, answers and when it goes quiet.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::{
    WAIT, accept, cancel_request, close_code, config, connect, connect_with_protocols, fake_upstream, handshake_with,
    read_messages, send, server_message, startup_message, status_line, stays_unconnected,
};
use fastwebsockets::{Frame, OpCode, Payload};
use futures_util::StreamExt;
use postgrejs_gateway_core::access::{self, AccessTokens};
use postgrejs_gateway_core::agents::Agents;
use postgrejs_gateway_core::oidc::{IssuerSettings, Oidc, Timing};
use postgrejs_gateway_core::session::Sessions;
use postgrejs_gateway_core::tunnel::{
    TunnelSettings, byte_stream, receive, send as send_message, serve_agents, yamux_config,
};
use postgrejs_gateway_core::wire::{ACCESS_TOKEN_PARAMETER, first_message_len, take_ticket};
use postgrejs_gateway_core::{
    CLOSE_SESSION_ENDED, Config, Live, Origins, SUBPROTOCOL, TOKEN_SUBPROTOCOL_PREFIX, Upstreams, serve_live,
};
use postgrejs_gateway_protocol::TUNNEL_SUBPROTOCOL;
use postgrejs_gateway_protocol::control::{Database, Decoder, Message, ServerRole};
use postgrejs_gateway_protocol::keys::{Keys, file_line, generate};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use tokio_yamux::{Session, StreamHandle};

/// A proxy with an agents' listener: its relay's address, its agents' listener's address, its
/// agents, and the key that admits `shop` and `accounting`.
struct Proxy {
    relay: SocketAddr,
    tunnel: SocketAddr,
    agents: Arc<Agents>,
    key: String,
    /// How often the agents are asked about roles.
    role_checks: watch::Sender<Duration>,
    /// The relay's live settings, the access tokens among them.
    live: Live,
    sessions: Arc<Sessions>,
}

async fn proxy(upstreams: Upstreams, settings: TunnelSettings) -> Proxy {
    proxy_with(upstreams, settings, true).await
}

/// [`proxy`], refusing a login the server lets in without a password unless
/// `allow_passwordless`.
async fn proxy_with(upstreams: Upstreams, settings: TunnelSettings, allow_passwordless: bool) -> Proxy {
    proxy_from(upstreams, settings, allow_passwordless, None, None).await
}

/// A proxy with no upstreams that takes the access tokens of `file`, a token file's text, and
/// refuses passwordless logins.
async fn proxy_with_access(file: &str) -> Proxy {
    let tokens = AccessTokens::parse(file).unwrap();
    proxy_from(Upstreams::new(), TunnelSettings::default(), false, Some(tokens), None).await
}

/// A proxy with no upstreams that takes the tokens of `oidc`'s issuers, and refuses passwordless
/// logins.
async fn proxy_with_oidc(oidc: Arc<Oidc>) -> Proxy {
    proxy_from(Upstreams::new(), TunnelSettings::default(), false, None, Some(oidc)).await
}

async fn proxy_from(
    upstreams: Upstreams,
    settings: TunnelSettings,
    allow_passwordless: bool,
    access_tokens: Option<AccessTokens>,
    oidc: Option<Arc<Oidc>>,
) -> Proxy {
    let key = generate();
    let keys = Keys::parse(&file_line(&key, &["shop", "accounting"])).unwrap();
    let agents = Agents::new(keys);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tunnel = listener.local_addr().unwrap();
    let sessions = Sessions::new(Default::default());
    let (role_checks, watched) = watch::channel(Duration::from_secs(60));
    tokio::spawn(serve_agents(
        listener,
        Live::with(Origins::any(), None),
        agents.clone(),
        sessions.clone(),
        watched,
        settings,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = listener.local_addr().unwrap();
    let config = Config {
        upstreams,
        agents: agents.clone(),
        allow_passwordless,
        access_tokens: access_tokens.map(Arc::new),
        oidc,
        ..config(String::new())
    };
    let live = Live::new(&config);
    tokio::spawn(serve_live(listener, config, sessions.clone(), live.clone()));
    Proxy {
        relay,
        tunnel,
        agents,
        key,
        role_checks,
        live,
        sessions,
    }
}

fn database(name: &str) -> Database {
    Database {
        name: name.into(),
        server_version: "18.1".into(),
        role: ServerRole::Primary,
    }
}

/// An agent the test drives: its control stream and the streams the proxy opens to it.
struct FakeAgent {
    control: StreamHandle,
    decoder: Decoder,
    streams: mpsc::UnboundedReceiver<StreamHandle>,
}

impl FakeAgent {
    async fn connect(proxy: &Proxy) -> Self {
        let auth = format!("Bearer {}", proxy.key);
        let ws = handshake_with(
            proxy.tunnel,
            &[("Sec-WebSocket-Protocol", TUNNEL_SUBPROTOCOL), ("Authorization", &auth)],
        )
        .await
        .unwrap();
        let mut session = Session::new_client(byte_stream(ws), yamux_config());
        let mut opener = session.control();
        let (tx, streams) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(Ok(stream)) = session.next().await {
                if tx.send(stream).is_err() {
                    break;
                }
            }
        });
        let control = opener.open_stream().await.unwrap();
        FakeAgent {
            control,
            decoder: Decoder::new(),
            streams,
        }
    }

    async fn say(&mut self, message: Message) {
        send_message(&mut self.control, &message).await.unwrap();
    }

    /// The next control message from the proxy, `None` once the control stream has ended.
    async fn hear(&mut self) -> Option<Message> {
        timeout(WAIT, receive(&mut self.control, &mut self.decoder))
            .await
            .unwrap()
            .ok()
            .flatten()
    }

    /// Says `hello` for `databases` and returns the proxy's answer.
    async fn hello(&mut self, v: u16, databases: &[&str]) -> Message {
        self.hello_with(v, databases, false).await
    }

    /// [`Self::hello`], offering token logins and logins with an access token when
    /// `token_logins`, as an agent of this build does.
    async fn hello_with(&mut self, v: u16, databases: &[&str], token_logins: bool) -> Message {
        self.hello_offering(v, databases, token_logins, token_logins).await
    }

    /// [`Self::hello`], offering token logins when `token_logins` and logins with an access token
    /// when `access_logins`.
    async fn hello_offering(&mut self, v: u16, databases: &[&str], token_logins: bool, access_logins: bool) -> Message {
        self.say(Message::Hello {
            v,
            min_v: None,
            agent: "test-agent".into(),
            databases: databases.iter().map(|d| database(d)).collect(),
            token_logins,
            access_logins,
        })
        .await;
        self.hear().await.unwrap()
    }

    /// The next stream the proxy opens.
    async fn next_stream(&mut self) -> StreamHandle {
        timeout(WAIT, self.streams.recv()).await.unwrap().unwrap()
    }
}

/// Waits until `agents` holds `n` agents.
async fn until_agents(agents: &Agents, n: usize) {
    timeout(WAIT, async {
        while agents.len() != n {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

fn upgrade_head(addr: SocketAddr, extra: &str) -> String {
    format!(
        "GET / HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13{extra}"
    )
}

#[tokio::test]
async fn refuses_a_handshake_without_the_subprotocol_or_a_known_key() {
    let proxy = proxy(Upstreams::new(), TunnelSettings::default()).await;
    let tunnel = proxy.tunnel;
    let protocol = format!("\r\nSec-WebSocket-Protocol: {TUNNEL_SUBPROTOCOL}");
    let key = format!("\r\nAuthorization: Bearer {}", proxy.key);
    let wrong = format!("\r\nAuthorization: Bearer {}", generate());
    for (extra, expected) in [
        (key.clone(), "400"),
        (protocol.clone(), "401"),
        (format!("{protocol}{wrong}"), "401"),
    ] {
        let status = status_line(tunnel, &upgrade_head(tunnel, &extra)).await;
        assert!(status.starts_with(&format!("HTTP/1.1 {expected}")), "{status}");
    }
    let status = status_line(tunnel, &format!("GET / HTTP/1.1\r\nHost: {tunnel}")).await;
    assert!(status.starts_with("HTTP/1.1 426"), "{status}");
}

#[tokio::test]
async fn relays_a_login_through_the_agent_that_serves_its_database() {
    let proxy = proxy(Upstreams::new(), TunnelSettings::default()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    assert_eq!(
        agent.hello(1, &["shop"]).await,
        Message::Welcome {
            v: 1,
            proxies: vec![],
            address: None
        }
    );
    assert_eq!(proxy.agents.len(), 1);

    let mut client = connect(proxy.relay).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let mut stream = agent.next_stream().await;
    let mut got = vec![0u8; startup.len()];
    timeout(WAIT, stream.read_exact(&mut got)).await.unwrap().unwrap();
    assert_eq!(got, startup);

    let ok = server_message(b'R', &0u32.to_be_bytes());
    stream.write_all(&ok).await.unwrap();
    stream.flush().await.unwrap();
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(&frame.payload[..], &ok[..]);

    // The client's close reaches the agent as the end of the stream.
    client.write_frame(Frame::close(1000, b"")).await.unwrap();
    let mut rest = Vec::new();
    timeout(WAIT, stream.read_to_end(&mut rest)).await.unwrap().unwrap();
    assert!(rest.is_empty());
}

/// A server behind an agent that asks for the password in cleartext, or for its MD5 hash, would
/// show it to the agent. The proxy refuses the login instead of relaying the request.
#[tokio::test]
async fn refuses_a_cleartext_or_md5_password_request_through_an_agent() {
    let proxy = proxy(Upstreams::new(), TunnelSettings::default()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello(1, &["shop"]).await;
    for request in [
        server_message(b'R', &3u32.to_be_bytes()),
        server_message(b'R', b"\0\0\0\x05salt"),
    ] {
        let mut client = connect(proxy.relay).await;
        send(&mut client, &startup_message("alice", Some("shop"))).await;
        let mut stream = agent.next_stream().await;
        first_message(&mut stream).await;
        write(&mut stream, &request).await;
        assert_eq!(refusal_code(&mut client).await, "28000");
        // The request never reached the client, and the agent's stream is closed.
        let mut rest = Vec::new();
        timeout(WAIT, stream.read_to_end(&mut rest)).await.unwrap().unwrap();
        assert!(rest.is_empty());
    }
}

/// An agent that stops reading one connection's stream, as when PostgreSQL is slow to read a
/// COPY, should hold up only that connection: another login on the tunnel should still reach it.
/* tokio-yamux 0.3.21 as published fails this: it queues each stream's frames in a channel of 8,
and while one frame waits for a full channel the session reads nothing else, the control stream's
pings included. A window of 256 KiB in 16 KiB frames is 16 frames, so the second login never
reached the agent. The workspace builds the patched copy in vendor/tokio-yamux instead. */
#[tokio::test]
async fn keeps_a_tunnel_flowing_past_a_stream_the_agent_stops_reading() {
    let proxy = proxy(Upstreams::new(), TunnelSettings::default()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello(1, &["shop"]).await;

    let mut copying = connect(proxy.relay).await;
    send(&mut copying, &startup_message("alice", Some("shop"))).await;
    let mut unread = agent.next_stream().await;
    first_message(&mut unread).await;
    write(&mut unread, &server_message(b'R', &0u32.to_be_bytes())).await;
    let data = server_message(b'd', &[0u8; 16 * 1024]);
    let copy = tokio::spawn(async move {
        // Until the writes block, which is when every buffer on the way is full.
        while let Ok(Ok(())) = timeout(
            Duration::from_millis(300),
            copying.write_frame(Frame::binary(Payload::Borrowed(&data))),
        )
        .await
        {}
        copying
    });
    tokio::time::sleep(Duration::from_secs(1)).await;

    let mut client = connect(proxy.relay).await;
    let startup = startup_message("bob", Some("shop"));
    send(&mut client, &startup).await;
    let mut stream = agent.next_stream().await;
    assert_eq!(first_message(&mut stream).await, startup);
    let ok = server_message(b'R', &0u32.to_be_bytes());
    write(&mut stream, &ok).await;
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(&frame.payload[..], &ok[..]);
    drop(copy.await);
    drop(unread);
}

#[tokio::test]
async fn refuses_a_database_its_key_does_not_admit() {
    let proxy = proxy(Upstreams::new(), TunnelSettings::default()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    let Message::Refused { reason } = agent.hello(1, &["shop", "hr"]).await else {
        panic!("not refused");
    };
    assert_eq!(reason, "the registration key does not admit database hr");
    assert!(proxy.agents.is_empty());
}

#[tokio::test]
async fn refuses_a_version_it_does_not_speak() {
    let proxy = proxy(Upstreams::new(), TunnelSettings::default()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    let Message::Refused { reason } = agent.hello(9, &["shop"]).await else {
        panic!("not refused");
    };
    assert!(reason.contains("upgrade the proxy"), "{reason}");
}

/// An agent wins over an upstream for its database; once it is gone, the upstream takes over.
#[tokio::test]
async fn prefers_an_agent_and_falls_back_to_the_upstream_without_it() {
    let (upstream, addr) = fake_upstream().await;
    let proxy = proxy(Upstreams::single(addr), TunnelSettings::default()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello(1, &["shop"]).await;

    let mut client = connect(proxy.relay).await;
    send(&mut client, &startup_message("alice", Some("shop"))).await;
    agent.next_stream().await;
    assert!(stays_unconnected(&upstream).await);

    // A database the agent does not serve goes to the upstream.
    let mut client = connect(proxy.relay).await;
    let startup = startup_message("alice", Some("accounting"));
    send(&mut client, &startup).await;
    accept(&upstream, &startup).await;

    drop(agent);
    until_agents(&proxy.agents, 0).await;
    let mut client = connect(proxy.relay).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    accept(&upstream, &startup).await;
}

#[tokio::test]
async fn takes_an_update_its_key_admits_and_refuses_one_it_does_not() {
    let proxy = proxy(Upstreams::new(), TunnelSettings::default()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello(1, &["shop"]).await;
    assert!(proxy.agents.pick("accounting").is_none());
    agent
        .say(Message::Update {
            databases: vec![database("accounting")],
        })
        .await;
    timeout(WAIT, async {
        while proxy.agents.pick("accounting").is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(proxy.agents.pick("shop").is_none());

    agent
        .say(Message::Update {
            databases: vec![database("hr")],
        })
        .await;
    assert!(matches!(agent.hear().await, Some(Message::Refused { .. })));
    until_agents(&proxy.agents, 0).await;
}

#[tokio::test]
async fn answers_pings_and_ends_a_silent_tunnel() {
    let settings = TunnelSettings {
        heartbeat: Duration::from_millis(50),
        timeout: Duration::from_millis(300),
        ..TunnelSettings::default()
    };
    let proxy = proxy(Upstreams::new(), settings).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello(1, &["shop"]).await;
    agent.say(Message::Ping { id: 5 }).await;
    // The proxy's own pings may come first.
    loop {
        match agent.hear().await.unwrap() {
            Message::Pong { id } => {
                assert_eq!(id, 5);
                break;
            }
            Message::Ping { .. } => {}
            other => panic!("{other:?}"),
        }
    }
    // From now on the agent says nothing.
    until_agents(&proxy.agents, 0).await;
}

#[tokio::test]
async fn closes_the_tunnel_of_an_agent_whose_key_is_withdrawn() {
    let proxy = proxy(Upstreams::new(), TunnelSettings::default()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello(1, &["shop"]).await;
    let other = generate();
    assert_eq!(
        proxy
            .agents
            .set_keys(Keys::parse(&file_line(&other, &["shop"])).unwrap()),
        1
    );
    assert_eq!(
        agent.hear().await,
        Some(Message::Refused {
            reason: "its registration key no longer admits its databases".into()
        })
    );
    until_agents(&proxy.agents, 0).await;
}

/// The backend key the server hands out at login routes a later cancel to the same agent.
#[tokio::test]
async fn sends_a_cancel_to_the_agent_holding_its_backend() {
    let (upstream, addr) = fake_upstream().await;
    let proxy = proxy(Upstreams::single(addr), TunnelSettings::default()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello(1, &["shop"]).await;

    let (mut client, _) = connect_with_protocols(proxy.relay, &[common::SUBPROTOCOL_V1]).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let mut stream = agent.next_stream().await;
    let mut got = vec![0u8; startup.len()];
    stream.read_exact(&mut got).await.unwrap();
    let mut login = server_message(b'R', &0u32.to_be_bytes());
    login.extend(server_message(b'K', &[0, 0, 0x10, 0x92, 0xde, 0xad, 0xbe, 0xef]));
    login.extend(server_message(b'Z', b"I"));
    stream.write_all(&login).await.unwrap();
    stream.flush().await.unwrap();
    read_messages(&mut client, 4).await;

    let mut canceller = connect(proxy.relay).await;
    let cancel = cancel_request(4242, 0xdead_beef);
    send(&mut canceller, &cancel).await;
    canceller.write_frame(Frame::close(1000, b"")).await.unwrap();
    let mut cancelled = agent.next_stream().await;
    let mut got = Vec::new();
    timeout(WAIT, cancelled.read_to_end(&mut got)).await.unwrap().unwrap();
    assert_eq!(got, cancel);
    assert!(stays_unconnected(&upstream).await);

    // One with no record goes to the upstream and the agent both.
    let mut canceller = connect(proxy.relay).await;
    let unknown = cancel_request(1, 2);
    send(&mut canceller, &unknown).await;
    accept(&upstream, &unknown).await;
    let mut cancelled = agent.next_stream().await;
    let mut got = vec![0u8; unknown.len()];
    cancelled.read_exact(&mut got).await.unwrap();
    assert_eq!(got, unknown);
    drop(cancelled);
    let frame = timeout(WAIT, canceller.read_frame()).await.unwrap().unwrap();
    assert!(matches!(frame.opcode, OpCode::Close));
}

/// The `welcome` names this proxy's address and every proxy, a changed list follows as
/// `proxies`, and a proxy that is stopping says `goaway` and routes no more logins through its
/// agents, also to one that registers after.
#[tokio::test]
async fn tells_its_agents_about_the_other_proxies_and_its_departure() {
    let proxy = proxy(Upstreams::new(), TunnelSettings::default()).await;
    proxy.agents.set_address(Some("10.0.1.7:9443".into()));
    proxy
        .agents
        .set_proxies(vec!["10.0.1.7:9443".into(), "10.0.1.8:9443".into()]);
    let mut agent = FakeAgent::connect(&proxy).await;
    assert_eq!(
        agent.hello(1, &["shop"]).await,
        Message::Welcome {
            v: 1,
            proxies: vec!["10.0.1.7:9443".into(), "10.0.1.8:9443".into()],
            address: Some("10.0.1.7:9443".into()),
        }
    );
    // The same list again says nothing; a new one is sent.
    proxy
        .agents
        .set_proxies(vec!["10.0.1.7:9443".into(), "10.0.1.8:9443".into()]);
    proxy.agents.set_proxies(vec!["10.0.1.7:9443".into()]);
    assert_eq!(
        agent.hear().await,
        Some(Message::Proxies {
            proxies: vec!["10.0.1.7:9443".into()]
        })
    );

    assert!(proxy.agents.pick("shop").is_some());
    proxy.agents.go_away();
    assert!(proxy.agents.leaving());
    assert_eq!(agent.hear().await, Some(Message::Goaway));
    assert!(proxy.agents.pick("shop").is_none());

    let mut late = FakeAgent::connect(&proxy).await;
    assert!(matches!(late.hello(1, &["shop"]).await, Message::Welcome { .. }));
    assert_eq!(late.hear().await, Some(Message::Goaway));
}

/// The agent stands in for the monitor: the proxy asks it about the roles of the sessions on its
/// databases, and ends those it says can no longer log in.
#[tokio::test]
async fn ends_the_sessions_of_roles_an_agent_reports_locked() {
    let proxy = proxy(Upstreams::new(), TunnelSettings::default()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello(1, &["shop"]).await;

    let mut client = connect(proxy.relay).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let mut stream = agent.next_stream().await;
    let mut got = vec![0u8; startup.len()];
    timeout(WAIT, stream.read_exact(&mut got)).await.unwrap().unwrap();
    stream.write_all(&common::login_ok()).await.unwrap();
    stream.flush().await.unwrap();
    // AuthenticationOk, ParameterStatus, BackendKeyData, the token, ReadyForQuery.
    read_messages(&mut client, 5).await;

    proxy.role_checks.send_replace(Duration::from_millis(50));
    let asked = loop {
        match agent.hear().await.unwrap() {
            Message::Ping { id } => agent.say(Message::Pong { id }).await,
            other => break other,
        }
    };
    assert_eq!(
        asked,
        Message::CheckRoles {
            roles: vec!["alice".into()]
        }
    );
    agent
        .say(Message::Locked {
            roles: vec!["alice".into()],
        })
        .await;
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_SESSION_ENDED);
}

/// Reads the first message the proxy sends on `stream`, whole.
async fn first_message(stream: &mut StreamHandle) -> Vec<u8> {
    let mut message = vec![0u8; 4];
    timeout(WAIT, stream.read_exact(&mut message)).await.unwrap().unwrap();
    let len = first_message_len(&message).unwrap().unwrap();
    message.resize(len, 0);
    timeout(WAIT, stream.read_exact(&mut message[4..]))
        .await
        .unwrap()
        .unwrap();
    message
}

/// Reads one message of the client's off `stream`, whole: its type and body.
async fn client_message(stream: &mut StreamHandle) -> (u8, Vec<u8>) {
    let mut head = [0u8; 5];
    timeout(WAIT, stream.read_exact(&mut head)).await.unwrap().unwrap();
    let len = u32::from_be_bytes(head[1..5].try_into().unwrap()) as usize;
    let mut body = vec![0u8; len - 4];
    timeout(WAIT, stream.read_exact(&mut body)).await.unwrap().unwrap();
    (head[0], body)
}

async fn write(stream: &mut StreamHandle, bytes: &[u8]) {
    stream.write_all(bytes).await.unwrap();
    stream.flush().await.unwrap();
}

/// Logs alice in to shop through `agent` with her password, and returns the session's token.
async fn first_login(proxy: &Proxy, agent: &mut FakeAgent) -> (common::Client, String) {
    let (mut client, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL]).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let mut stream = agent.next_stream().await;
    // No token yet, so no ticket either.
    assert_eq!(first_message(&mut stream).await, startup);
    // The password request and, as if the client had answered it, the rest of the login.
    write(&mut stream, &[scram_request(), common::login_ok()].concat()).await;
    let messages = read_messages(&mut client, 6).await;
    (client, common::token_of(&messages[4].1).unwrap())
}

/// A new connection that presents `token` and logs in as alice to shop.
async fn with_token(proxy: &Proxy, token: &str) -> common::Client {
    let presented = format!("{TOKEN_SUBPROTOCOL_PREFIX}{token}");
    let (mut client, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL, &presented]).await;
    send(&mut client, &startup_message("alice", Some("shop"))).await;
    client
}

fn oauth_request() -> Vec<u8> {
    server_message(b'R', b"\0\0\0\x0aOAUTHBEARER\0\0")
}

fn scram_request() -> Vec<u8> {
    server_message(b'R', b"\0\0\0\x0aSCRAM-SHA-256\0\0")
}

/// A connection with a live token reaches the server without the password: the proxy sends the
/// agent a ticket, answers the server's OAUTHBEARER request with it, and the client sees the login
/// start at AuthenticationOk. The proxy refuses passwordless logins, and does not take this one
/// for one.
#[tokio::test]
async fn logs_a_token_in_without_the_password() {
    let proxy = proxy_with(Upstreams::new(), TunnelSettings::default(), false).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello_with(1, &["shop"], true).await;
    let (_first, token) = first_login(&proxy, &mut agent).await;

    let mut client = with_token(&proxy, &token).await;
    let mut stream = agent.next_stream().await;
    let ticketed = take_ticket(&first_message(&mut stream).await).unwrap().unwrap();
    assert_eq!(ticketed.message, startup_message("alice", Some("shop")));
    assert_eq!(
        (ticketed.startup.user.as_str(), ticketed.startup.database.as_str()),
        ("alice", "shop")
    );
    assert_eq!(ticketed.ticket.len(), 43);
    assert!(!ticketed.session.is_empty());

    write(&mut stream, &oauth_request()).await;
    let (kind, body) = client_message(&mut stream).await;
    assert_eq!(kind, b'p');
    let bearer = format!("auth=Bearer {}\x01\x01", ticketed.ticket);
    assert!(
        body.starts_with(b"OAUTHBEARER\0") && body.ends_with(bearer.as_bytes()),
        "{body:?}"
    );

    write(&mut stream, &common::login_ok()).await;
    let messages = read_messages(&mut client, 5).await;
    assert_eq!(
        messages[0],
        (b'R', vec![0, 0, 0, 0]),
        "the client never sees the OAuth request"
    );
    assert!(common::token_of(&messages[3].1).is_some());
    assert_eq!(messages[4].0, b'Z');
}

/// Whatever goes wrong with a token login, the proxy logs in again through the agent's usual
/// route, and the client answers the server's password request as it did before phase 5.
#[tokio::test]
async fn falls_back_to_the_password_when_a_token_login_fails() {
    let proxy = proxy_with(Upstreams::new(), TunnelSettings::default(), false).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello_with(1, &["shop"], true).await;
    let (_first, token) = first_login(&proxy, &mut agent).await;
    let refusal = server_message(b'E', b"SFATAL\0C28000\0Mnope\0\0");

    for case in ["no oauth", "refused ticket", "refused login"] {
        let mut client = with_token(&proxy, &token).await;
        let mut stream = agent.next_stream().await;
        assert!(
            take_ticket(&first_message(&mut stream).await).unwrap().is_some(),
            "{case}"
        );
        match case {
            // The token route's pg_hba.conf line is not oauth.
            "no oauth" => write(&mut stream, &scram_request()).await,
            "refused ticket" => {
                write(&mut stream, &oauth_request()).await;
                client_message(&mut stream).await;
                let mut fail = vec![0, 0, 0, 11];
                fail.extend_from_slice(b"{\"status\":\"invalid_token\"}");
                write(&mut stream, &server_message(b'R', &fail)).await;
                assert_eq!(client_message(&mut stream).await, (b'p', b"\x01".to_vec()), "{case}");
                write(&mut stream, &refusal).await;
            }
            _ => {
                write(&mut stream, &oauth_request()).await;
                client_message(&mut stream).await;
                write(&mut stream, &refusal).await;
            }
        }
        let mut again = agent.next_stream().await;
        assert_eq!(
            first_message(&mut again).await,
            startup_message("alice", Some("shop")),
            "{case}"
        );
        write(&mut again, &scram_request()).await;
        let messages = read_messages(&mut client, 1).await;
        assert_eq!(messages[0].0, b'R', "{case}");
        assert!(messages[0].1.ends_with(b"SCRAM-SHA-256\0\0"), "{case}");
    }
}

/// An agent that did not offer token logins gets a token's login as it is, with no ticket.
#[tokio::test]
async fn sends_no_ticket_to_an_agent_without_token_logins() {
    let proxy = proxy(Upstreams::new(), TunnelSettings::default()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello(1, &["shop"]).await;
    let (_first, token) = first_login(&proxy, &mut agent).await;
    let _client = with_token(&proxy, &token).await;
    let mut stream = agent.next_stream().await;
    assert_eq!(first_message(&mut stream).await, startup_message("alice", Some("shop")));
}

/// A `StartupMessage` of protocol 3.0 with these parameters, in this order.
fn startup_with(params: &[(&str, &str)]) -> Vec<u8> {
    let mut body = 196_608u32.to_be_bytes().to_vec();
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

/// A new token for `role`, and the access token file line that admits it to `databases`.
fn access_token(role: &str, databases: &[&str], expires: Option<i64>) -> (String, String) {
    let token = access::generate();
    let line = access::file_line(&token, role, databases, expires);
    (token, line)
}

/// Reads the `ErrorResponse` a refused login gets, and the close frame after it, and returns
/// the error's SQLSTATE.
async fn refusal_code(client: &mut common::Client) -> String {
    let messages = read_messages(client, 1).await;
    assert_eq!(messages[0].0, b'E');
    let fields = String::from_utf8_lossy(&messages[0].1).into_owned();
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(frame.opcode, OpCode::Close);
    let code = fields.split('\0').find_map(|f| f.strip_prefix('C')).unwrap();
    code.to_string()
}

/// A login that presents an access token and names no role goes through the agent's token
/// route as the token's role, without the access token, and gets a session as any login does.
#[tokio::test]
async fn logs_in_with_an_access_token_as_its_role() {
    let (token, line) = access_token("kiosk", &["shop"], None);
    let proxy = proxy_with_access(&line).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello_with(1, &["shop"], true).await;

    let (mut client, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL]).await;
    let startup = startup_with(&[("database", "shop"), (ACCESS_TOKEN_PARAMETER, &token)]);
    send(&mut client, &startup).await;
    let mut stream = agent.next_stream().await;
    let ticketed = take_ticket(&first_message(&mut stream).await).unwrap().unwrap();
    assert_eq!(
        ticketed.message,
        startup_with(&[("database", "shop"), ("user", "kiosk")]),
        "the role filled in, the access token gone"
    );
    assert!(ticketed.access_login, "marked for the agent to check the role");

    write(&mut stream, &oauth_request()).await;
    let (kind, body) = client_message(&mut stream).await;
    assert_eq!(kind, b'p');
    assert!(body.ends_with(format!("auth=Bearer {}\x01\x01", ticketed.ticket).as_bytes()));
    write(&mut stream, &common::login_ok()).await;
    let messages = read_messages(&mut client, 5).await;
    assert_eq!(messages[0], (b'R', vec![0, 0, 0, 0]));
    let gateway_token = common::token_of(&messages[3].1).unwrap();
    assert_eq!(messages[4].0, b'Z');
    assert_eq!(proxy.sessions.len(), 1);

    // The session it opened is the one the ticket named, and its token logs in again as kiosk.
    let claims = proxy.sessions.check(&gateway_token).await.unwrap();
    assert_eq!(claims.sid, ticketed.session);
    assert_eq!((claims.sub.as_str(), claims.aud.as_str()), ("kiosk", "shop"));
}

/// Beside a gateway token an access token is not needed: it is taken out all the same, and the
/// login rejoins the token's session.
#[tokio::test]
async fn takes_an_access_token_out_beside_a_gateway_token() {
    let (access, line) = access_token("alice", &["shop"], None);
    let proxy = proxy_with_access(&line).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello_with(1, &["shop"], true).await;
    let (_first, token) = first_login(&proxy, &mut agent).await;

    let presented = format!("{TOKEN_SUBPROTOCOL_PREFIX}{token}");
    let (mut client, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL, &presented]).await;
    let startup = startup_with(&[
        ("user", "alice"),
        ("database", "shop"),
        (ACCESS_TOKEN_PARAMETER, &access),
    ]);
    send(&mut client, &startup).await;
    let mut stream = agent.next_stream().await;
    let ticketed = take_ticket(&first_message(&mut stream).await).unwrap().unwrap();
    assert_eq!(ticketed.message, startup_message("alice", Some("shop")));
    let claims = proxy.sessions.check(&token).await.unwrap();
    assert_eq!(ticketed.session, claims.sid);
}

/// Every access token that cannot get its login gets `28000` before any server sees it: one not
/// in the file, one past its last day, one for another database, one for another role than the
/// login names, and one for a database no agent with token logins serves.
#[tokio::test]
async fn refuses_access_tokens_it_cannot_admit() {
    let today = access::today();
    let (good, good_line) = access_token("kiosk", &["shop", "accounting"], Some(today));
    let (expired, expired_line) = access_token("kiosk", &["shop"], Some(today - 1));
    let (narrow, narrow_line) = access_token("kiosk", &["accounting"], None);
    let proxy = proxy_with_access(&[good_line, expired_line, narrow_line].join("\n")).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello_with(1, &["shop"], true).await;
    // accounting has an agent that takes token logins, but does not check an access token's role.
    let mut other = FakeAgent::connect(&proxy).await;
    other.hello_offering(1, &["accounting"], true, false).await;

    let unknown = access::generate();
    let cases: [(&str, Vec<(&str, &str)>); 5] = [
        (
            "unknown",
            vec![("database", "shop"), (ACCESS_TOKEN_PARAMETER, &unknown)],
        ),
        (
            "expired",
            vec![("database", "shop"), (ACCESS_TOKEN_PARAMETER, &expired)],
        ),
        (
            "database",
            vec![("database", "shop"), (ACCESS_TOKEN_PARAMETER, &narrow)],
        ),
        (
            "role",
            vec![("user", "alice"), ("database", "shop"), (ACCESS_TOKEN_PARAMETER, &good)],
        ),
        (
            "no agent",
            vec![("database", "accounting"), (ACCESS_TOKEN_PARAMETER, &good)],
        ),
    ];
    for (case, params) in cases {
        let (mut client, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL]).await;
        send(&mut client, &startup_with(&params)).await;
        assert_eq!(refusal_code(&mut client).await, "28000", "{case}");
    }
    // Not one of them reached an agent.
    assert!(timeout(Duration::from_millis(200), agent.streams.recv()).await.is_err());
    assert!(timeout(Duration::from_millis(200), other.streams.recv()).await.is_err());

    // The token that is good gets in, its last day included, and an empty user is its role.
    let (mut client, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL]).await;
    let startup = startup_with(&[("user", ""), (ACCESS_TOKEN_PARAMETER, &good), ("database", "shop")]);
    send(&mut client, &startup).await;
    let mut stream = agent.next_stream().await;
    let ticketed = take_ticket(&first_message(&mut stream).await).unwrap().unwrap();
    assert_eq!(
        ticketed.message,
        startup_with(&[("user", "kiosk"), ("database", "shop")])
    );

    // Once the tokens are gone, it gets 28000 as well.
    proxy.live.set_access_tokens(None);
    let (mut client, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL]).await;
    send(&mut client, &startup).await;
    assert_eq!(refusal_code(&mut client).await, "28000");
}

/// An access token's login that the token route does not get in has no password to fall back
/// to: the client gets `28000`, and no second login is tried.
#[tokio::test]
async fn refuses_an_access_token_whose_token_login_fails() {
    let (token, line) = access_token("kiosk", &["shop"], None);
    let proxy = proxy_with_access(&line).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello_with(1, &["shop"], true).await;

    let (mut client, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL]).await;
    send(
        &mut client,
        &startup_with(&[("database", "shop"), (ACCESS_TOKEN_PARAMETER, &token)]),
    )
    .await;
    let mut stream = agent.next_stream().await;
    first_message(&mut stream).await;
    // The token route's pg_hba.conf line is not oauth.
    write(&mut stream, &scram_request()).await;
    assert_eq!(refusal_code(&mut client).await, "28000");
    assert!(timeout(Duration::from_millis(200), agent.streams.recv()).await.is_err());
    assert!(proxy.sessions.is_empty());
}

/// A session opened with an access token reconnects with its gateway token through an agent that
/// takes token logins, even when an agent without them has fewer connections: the session has no
/// password to fall back to.
#[tokio::test]
async fn reconnects_an_access_token_session_through_a_token_login() {
    let (access, line) = access_token("kiosk", &["shop"], None);
    let proxy = proxy_with_access(&line).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello_with(1, &["shop"], true).await;

    let (mut client, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL]).await;
    send(
        &mut client,
        &startup_with(&[("database", "shop"), (ACCESS_TOKEN_PARAMETER, &access)]),
    )
    .await;
    let mut stream = agent.next_stream().await;
    let first = take_ticket(&first_message(&mut stream).await).unwrap().unwrap();
    write(&mut stream, &oauth_request()).await;
    client_message(&mut stream).await;
    write(&mut stream, &common::login_ok()).await;
    let messages = read_messages(&mut client, 5).await;
    let token = common::token_of(&messages[3].1).unwrap();

    // An agent without token logins, and with no connection open yet.
    let mut plain = FakeAgent::connect(&proxy).await;
    plain.hello(1, &["shop"]).await;
    until_agents(&proxy.agents, 2).await;

    let presented = format!("{TOKEN_SUBPROTOCOL_PREFIX}{token}");
    let (mut again, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL, &presented]).await;
    // As the driver sends it: no role, which is the session's.
    send(&mut again, &startup_with(&[("user", ""), ("database", "shop")])).await;
    let mut stream = agent.next_stream().await;
    let ticketed = take_ticket(&first_message(&mut stream).await).unwrap().unwrap();
    assert_eq!(ticketed.session, first.session);
    assert_eq!(ticketed.startup.user, "kiosk", "the session's role filled in");
    assert!(!ticketed.access_login, "a reconnect presents no access token");
    assert!(timeout(Duration::from_millis(200), plain.streams.recv()).await.is_err());
}

/// An identity provider's token logs in as the role its claim names, through the token route,
/// and the session it opens is not tied to the access token file. A JWT to a proxy with no
/// `[[access.oidc]]`, and one for a role outside the patterns, get `28000`.
#[tokio::test]
async fn logs_in_with_an_identity_providers_token() {
    let signer = common::idp::Signer::ed25519();
    let idp = common::idp::Idp::start(serde_json::json!({ "keys": [signer.jwk("k1")] })).await;
    let settings = IssuerSettings {
        issuer: idp.issuer.clone(),
        audience: "postgrejs".into(),
        role_claim: "pg_role".into(),
        roles: vec!["shop_*".into()],
        databases: Some(vec!["shop".into()]),
        ca_file: None,
    };
    let oidc = Oidc::start(vec![settings], Timing::default()).unwrap();
    let now = postgrejs_gateway_core::token::unix_now();
    let token_for = |role: &str| {
        let claims = serde_json::json!({
            "iss": idp.issuer, "aud": "postgrejs", "pg_role": role, "exp": now + 300,
        });
        signer.token_for("k1", &claims)
    };
    let jwt = token_for("shop_clerk");

    let plain = proxy_with_access(&access_token("kiosk", &["shop"], None).1).await;
    let (mut client, _) = connect_with_protocols(plain.relay, &[SUBPROTOCOL]).await;
    send(
        &mut client,
        &startup_with(&[("database", "shop"), (ACCESS_TOKEN_PARAMETER, &jwt)]),
    )
    .await;
    assert_eq!(refusal_code(&mut client).await, "28000");

    let proxy = proxy_with_oidc(oidc.clone()).await;
    let mut agent = FakeAgent::connect(&proxy).await;
    agent.hello_with(1, &["shop"], true).await;
    // The keys arrive in the background; wait until they have.
    timeout(WAIT, async {
        while oidc.check(&jwt, "shop").await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let (mut client, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL]).await;
    let other = token_for("hr_clerk");
    send(
        &mut client,
        &startup_with(&[("database", "shop"), (ACCESS_TOKEN_PARAMETER, &other)]),
    )
    .await;
    assert_eq!(refusal_code(&mut client).await, "28000");

    let (mut client, _) = connect_with_protocols(proxy.relay, &[SUBPROTOCOL]).await;
    send(
        &mut client,
        &startup_with(&[("database", "shop"), (ACCESS_TOKEN_PARAMETER, &jwt)]),
    )
    .await;
    let mut stream = agent.next_stream().await;
    let ticketed = take_ticket(&first_message(&mut stream).await).unwrap().unwrap();
    assert_eq!(
        ticketed.message,
        startup_with(&[("database", "shop"), ("user", "shop_clerk")])
    );
    write(&mut stream, &oauth_request()).await;
    client_message(&mut stream).await;
    write(&mut stream, &common::login_ok()).await;
    let messages = read_messages(&mut client, 5).await;
    assert_eq!(messages[4].0, b'Z');
    assert_eq!(proxy.sessions.len(), 1);
    // A reload of the token file leaves it alone.
    assert_eq!(proxy.sessions.end_opened_by(|_| false).await, 0);
    assert_eq!(proxy.sessions.len(), 1);
}
