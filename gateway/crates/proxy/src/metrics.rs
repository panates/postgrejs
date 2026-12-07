//! What the proxy reports on `[metrics] listen` (see `postgrejs_gateway_core::metrics`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use postgrejs_gateway_core::Live;
use postgrejs_gateway_core::agents::Agents;
use postgrejs_gateway_core::metrics::{Exposition, Kind, Source};
use postgrejs_gateway_core::session::Sessions;
use postgrejs_gateway_core::state::StateDb;

/// How long `/readyz` waits for the state database.
const STATE_CHECK: Duration = Duration::from_secs(2);

/// The proxy's parts the metrics read.
pub struct ProxyMetrics {
    /// The relay's listener.
    pub live: Live,
    /// The agents' listener, when there is one.
    pub agents_live: Option<Live>,
    pub sessions: Arc<Sessions>,
    pub agents: Arc<Agents>,
    /// The state database, when the proxy shares sessions through one.
    pub state: Option<Arc<StateDb>>,
    /// Set once the proxy has been told to stop.
    pub stopping: AtomicBool,
}

impl ProxyMetrics {
    /// Makes `/readyz` answer `503` from now on, while the proxy hands its agents over.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
    }
}

impl Source for ProxyMetrics {
    fn render(&self, out: &mut Exposition) {
        out.common("postgrejs_gateway");
        let stats = self.live.stats();
        out.family(
            "postgrejs_gateway_connections",
            Kind::Gauge,
            "WebSocket connections open now, cancel requests and logins in progress included.",
        )
        .sample(&[], stats.open());
        out.family(
            "postgrejs_gateway_relayed_bytes_total",
            Kind::Counter,
            "Bytes relayed between clients and their servers.",
        )
        .sample(&[("direction", "to_server")], stats.to_server())
        .sample(&[("direction", "to_client")], stats.to_client());
        let (per_address, in_all) = stats.refused();
        out.family(
            "postgrejs_gateway_handshakes_refused_total",
            Kind::Counter,
            "Connections dropped for going over [limits] handshakes_per_second_per_address or handshakes_per_second.",
        )
        .sample(&[("limit", "per_address")], per_address)
        .sample(&[("limit", "in_all")], in_all);
        let (per_address, in_all) = stats.refused_open();
        out.family(
            "postgrejs_gateway_connections_refused_total",
            Kind::Counter,
            "Connections dropped for going over [limits] connections_per_address or connections.",
        )
        .sample(&[("limit", "per_address")], per_address)
        .sample(&[("limit", "in_all")], in_all);
        out.family(
            "postgrejs_gateway_sessions",
            Kind::Gauge,
            "Sessions this proxy holds in memory: every session with a connection here, and with no state database every session.",
        )
        .sample(&[], self.sessions.len());
        out.family(
            "postgrejs_gateway_agents",
            Kind::Gauge,
            "Agents with a tunnel open to this proxy.",
        )
        .sample(&[], self.agents.len());
        let listeners = [("relay", Some(&self.live)), ("agents", self.agents_live.as_ref())];
        let expiries: Vec<(&str, u64)> = listeners
            .into_iter()
            .filter_map(|(name, live)| Some((name, live?.expiry()?)))
            .collect();
        if !expiries.is_empty() {
            let mut family = out.family(
                "postgrejs_gateway_certificate_expiry_timestamp_seconds",
                Kind::Gauge,
                "When the certificate each TLS listener serves expires, in Unix seconds.",
            );
            for (listener, at) in expiries {
                family.sample(&[("listener", listener)], at);
            }
        }
    }

    async fn ready(&self) -> Result<(), String> {
        if self.stopping.load(Ordering::Relaxed) {
            return Err("stopping".to_string());
        }
        if let Some(db) = &self.state {
            db.ping(STATE_CHECK).await.map_err(|e| format!("state database: {e}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use postgrejs_gateway_core::Origins;
    use postgrejs_gateway_protocol::keys::Keys;

    use super::*;

    #[tokio::test]
    async fn is_not_ready_once_stopping() {
        let metrics = ProxyMetrics {
            live: Live::with(Origins::any(), None),
            agents_live: None,
            sessions: Sessions::new(Default::default()),
            agents: Agents::new(Keys::default()),
            state: None,
            stopping: AtomicBool::new(false),
        };
        assert_eq!(metrics.ready().await, Ok(()));
        metrics.stop();
        assert_eq!(metrics.ready().await, Err("stopping".to_string()));
    }
}
