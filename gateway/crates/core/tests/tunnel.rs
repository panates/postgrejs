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
use fastwebsockets::{Frame, OpCode};
use futures_util::StreamExt;
use postgrejs_gateway_core::agents::Agents;
use postgrejs_gateway_core::session::Sessions;
use postgrejs_gateway_core::tunnel::{
    TunnelSettings, byte_stream, receive, send as send_message, serve_agents, yamux_config,
};
use postgrejs_gateway_core::{CLOSE_SESSION_ENDED, Config, Live, Origins, Upstreams, serve_with};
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
}

async fn proxy(upstreams: Upstreams, settings: TunnelSettings) -> Proxy {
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
        ..config(String::new())
    };
    tokio::spawn(serve_with(listener, config, sessions));
    Proxy {
        relay,
        tunnel,
        agents,
        key,
        role_checks,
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
        self.say(Message::Hello {
            v,
            min_v: None,
            agent: "test-agent".into(),
            databases: databases.iter().map(|d| database(d)).collect(),
            token_logins: false,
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
