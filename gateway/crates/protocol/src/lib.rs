//! The tunnel between `postgrejs-gateway` and `postgrejs-agent`, as far as both sides must agree on
//! it: the control messages, how their version is chosen, and the registration keys an agent
//! presents. The design is in docs/decisions/gateway.md, "The agent".
//!
//! The agent opens a WebSocket to the proxy's agent listener, asking for [`TUNNEL_SUBPROTOCOL`]
//! and sending its key as `Authorization: Bearer <key>`. Inside the WebSocket, yamux carries one
//! stream per browser connection, and stream 0 carries the [`control`] messages. A browser
//! connection's stream carries its PostgreSQL bytes unchanged, from the client's first message on,
//! with nothing in front of them.
//!
//! Nothing here touches the network: the types and codecs are tested on their own, and the proxy
//! and the agent bring the sockets.

pub mod control;
pub mod keys;
pub mod version;

/// The WebSocket subprotocol an agent asks for, and the proxy's agent listener chooses.
pub const TUNNEL_SUBPROTOCOL: &str = "postgrejs.tunnel";
