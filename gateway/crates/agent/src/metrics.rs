//! What the agent reports on `[metrics] listen` (see `postgrejs_gateway_core::metrics`): its
//! tunnels, the connections it relays, and their bytes. The extension serves none.

use std::collections::BTreeMap;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use postgrejs_gateway_core::metrics::{Exposition, Kind, Source};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// What the agent counts as it works.
#[derive(Debug, Default)]
pub struct AgentStats {
    /// Each proxy the agent dials, by its URL, and whether its tunnel is open.
    tunnels: Mutex<BTreeMap<String, bool>>,
    open: AtomicU64,
    to_server: AtomicU64,
    to_proxy: AtomicU64,
}

impl AgentStats {
    /// Each proxy the agent dials now, by its URL, and whether its tunnel is open.
    pub fn tunnels(&self) -> Vec<(String, bool)> {
        let tunnels = self.tunnels.lock().expect("not poisoned");
        tunnels.iter().map(|(url, up)| (url.clone(), *up)).collect()
    }

    /// The connections the agent relays now.
    pub fn open(&self) -> u64 {
        self.open.load(Ordering::Relaxed)
    }

    /// The bytes relayed to the server, and back to the proxies.
    pub fn relayed(&self) -> (u64, u64) {
        (
            self.to_server.load(Ordering::Relaxed),
            self.to_proxy.load(Ordering::Relaxed),
        )
    }

    /// Lists the proxy at `url`, its tunnel not open yet, until the result is dropped: when the
    /// agent stops dialling it, so does its series.
    pub(crate) fn dialling(self: &Arc<Self>, url: &str) -> Dialling {
        self.tunnels
            .lock()
            .expect("not poisoned")
            .insert(url.to_string(), false);
        Dialling {
            stats: self.clone(),
            url: url.to_string(),
        }
    }

    /// Counts a relayed connection open until the result is dropped.
    pub(crate) fn relaying(self: &Arc<Self>) -> Relaying {
        self.open.fetch_add(1, Ordering::Relaxed);
        Relaying(self.clone())
    }

    /// `server`, counting what is written to it and read from it.
    pub(crate) fn counting<S>(self: &Arc<Self>, server: S) -> Counted<S> {
        Counted {
            inner: server,
            stats: self.clone(),
        }
    }
}

/// A connection to the server whose bytes go into [`AgentStats::relayed`] as they pass, so that
/// a connection that ends in an error is counted as well.
pub(crate) struct Counted<S> {
    inner: S,
    stats: Arc<AgentStats>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        let read = (buf.filled().len() - before) as u64;
        self.stats.to_proxy.fetch_add(read, Ordering::Relaxed);
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = polled {
            self.stats.to_server.fetch_add(n as u64, Ordering::Relaxed);
        }
        polled
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A proxy in [`AgentStats::tunnels`].
pub(crate) struct Dialling {
    stats: Arc<AgentStats>,
    url: String,
}

impl Dialling {
    /// Records whether the tunnel is open.
    pub(crate) fn set_up(&self, up: bool) {
        self.stats
            .tunnels
            .lock()
            .expect("not poisoned")
            .insert(self.url.clone(), up);
    }
}

impl Drop for Dialling {
    fn drop(&mut self) {
        self.stats.tunnels.lock().expect("not poisoned").remove(&self.url);
    }
}

/// A connection in [`AgentStats::open`].
pub(crate) struct Relaying(Arc<AgentStats>);

impl Drop for Relaying {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The agent's metrics and readiness: ready while a tunnel to at least one proxy is open.
pub struct AgentMetrics(pub Arc<AgentStats>);

impl Source for AgentMetrics {
    fn render(&self, out: &mut Exposition) {
        out.common("postgrejs_agent");
        let tunnels = self.0.tunnels();
        let mut family = out.family(
            "postgrejs_agent_tunnel_up",
            Kind::Gauge,
            "Whether the tunnel to each proxy the agent dials is open: 1 when it is, 0 while dialling.",
        );
        for (url, up) in &tunnels {
            family.sample(&[("gateway", url)], u8::from(*up));
        }
        out.family(
            "postgrejs_agent_connections",
            Kind::Gauge,
            "Connections the agent relays to the server now.",
        )
        .sample(&[], self.0.open());
        let (to_server, to_proxy) = self.0.relayed();
        out.family(
            "postgrejs_agent_relayed_bytes_total",
            Kind::Counter,
            "Bytes relayed between the proxies and the server.",
        )
        .sample(&[("direction", "to_server")], to_server)
        .sample(&[("direction", "to_proxy")], to_proxy);
    }

    async fn ready(&self) -> Result<(), String> {
        match self.0.tunnels().iter().any(|(_, up)| *up) {
            true => Ok(()),
            false => Err("no tunnel to a proxy is open".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn is_ready_while_a_tunnel_is_open() {
        let stats = Arc::new(AgentStats::default());
        let metrics = AgentMetrics(stats.clone());
        assert!(metrics.ready().await.is_err());
        let seed = stats.dialling("wss://a.example.com");
        let direct = stats.dialling("wss://10.0.1.7:9443");
        assert!(metrics.ready().await.is_err());
        direct.set_up(true);
        assert_eq!(metrics.ready().await, Ok(()));

        let mut out = Exposition::default();
        metrics.render(&mut out);
        let text = out.as_str();
        assert!(
            text.contains("postgrejs_agent_tunnel_up{gateway=\"wss://10.0.1.7:9443\"} 1\n"),
            "{text}"
        );
        assert!(
            text.contains("postgrejs_agent_tunnel_up{gateway=\"wss://a.example.com\"} 0\n"),
            "{text}"
        );

        // A proxy no longer dialled leaves no series behind.
        drop(direct);
        assert_eq!(stats.tunnels(), vec![("wss://a.example.com".to_string(), false)]);
        assert!(metrics.ready().await.is_err());
        drop(seed);
        assert!(stats.tunnels().is_empty());

        let relaying = stats.relaying();
        assert_eq!(stats.open(), 1);
        drop(relaying);
        assert_eq!(stats.open(), 0);
    }

    #[tokio::test]
    async fn counts_the_bytes_both_ways() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let stats = Arc::new(AgentStats::default());
        let (ours, mut theirs) = tokio::io::duplex(64);
        let mut server = stats.counting(ours);
        server.write_all(b"startup").await.unwrap();
        theirs.write_all(b"ok").await.unwrap();
        let mut two = [0u8; 2];
        server.read_exact(&mut two).await.unwrap();
        server.flush().await.unwrap();
        server.shutdown().await.unwrap();
        assert_eq!(stats.relayed(), (7, 2));
    }
}
