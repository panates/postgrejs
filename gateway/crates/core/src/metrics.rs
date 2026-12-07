//! The metrics and health checks the proxy and the agent serve on an address of their own, never
//! on the port browsers reach: `GET /metrics` in Prometheus' text format, `GET /healthz`, which
//! answers whenever the process does, and `GET /readyz`, which answers `503` with the reason when
//! the program should get no traffic.
//!
//! What each program reports is its own [`Source`]. Labels only ever take values from a small,
//! fixed set (an event's name, a listener, a direction, a proxy the agent dials), never a role, a
//! database or a client's address: those would tell an onlooker who uses the database, and give
//! the metrics a series for every one of them.

use std::fmt::{Display, Write as _};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;

use crate::event;

/// The content type of Prometheus' text format.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// What a program reports.
pub trait Source: Send + Sync + 'static {
    /// Writes the program's metrics.
    fn render(&self, out: &mut Exposition);

    /// Whether the program should get traffic; the error is the reason it should not.
    fn ready(&self) -> impl Future<Output = Result<(), String>> + Send;
}

/// Serves `source`'s metrics and health checks on `listener` until it fails. Each connection runs
/// on its own task.
pub async fn serve<S: Source>(listener: TcpListener, source: Arc<S>) -> std::io::Result<()> {
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                event!(Error, "accept_failed", { error: e.to_string() }, "metrics: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let source = source.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req| answer(req, source.clone()));
            // A connection that sends no request is not held: hyper's header timeout needs a
            // timer to run at all.
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(crate::HANDSHAKE_TIMEOUT)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

async fn answer<S: Source>(
    req: Request<Incoming>,
    source: Arc<S>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let reply = |status: StatusCode, content_type: &str, body: String| {
        Ok(Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, content_type)
            .body(Full::new(Bytes::from(body)))
            .expect("a fixed response is valid"))
    };
    let text = "text/plain; charset=utf-8";
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return reply(StatusCode::METHOD_NOT_ALLOWED, text, "GET only\n".into());
    }
    match req.uri().path() {
        "/metrics" => {
            let mut out = Exposition::default();
            source.render(&mut out);
            reply(StatusCode::OK, CONTENT_TYPE, out.text)
        }
        "/healthz" => reply(StatusCode::OK, text, "ok\n".into()),
        "/readyz" => match source.ready().await {
            Ok(()) => reply(StatusCode::OK, text, "ready\n".into()),
            Err(why) => reply(StatusCode::SERVICE_UNAVAILABLE, text, format!("{why}\n")),
        },
        _ => reply(StatusCode::NOT_FOUND, text, "/metrics, /healthz or /readyz\n".into()),
    }
}

/// The kind of a metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Only ever goes up; its name ends in `_total`.
    Counter,
    /// Goes up and down.
    Gauge,
}

/// Metrics written in Prometheus' text format.
#[derive(Debug, Default)]
pub struct Exposition {
    text: String,
}

impl Exposition {
    /// Starts the metric `name`, writing its help and kind. Its samples follow.
    pub fn family(&mut self, name: &str, kind: Kind, help: &str) -> Family<'_> {
        let kind_name = match kind {
            Kind::Counter => "counter",
            Kind::Gauge => "gauge",
        };
        let help = help.replace('\\', "\\\\").replace('\n', "\\n");
        let _ = writeln!(self.text, "# HELP {name} {help}\n# TYPE {name} {kind_name}");
        Family {
            text: &mut self.text,
            name: name.to_string(),
        }
    }

    /// Writes `{prefix}_info`, which carries the version as a label, and `{prefix}_events_total`,
    /// what every program reports.
    pub fn common(&mut self, prefix: &str) {
        self.family(
            &format!("{prefix}_info"),
            Kind::Gauge,
            "The version running, as a label.",
        )
        .sample(&[("version", env!("CARGO_PKG_VERSION"))], 1);
        let mut events = self.family(
            &format!("{prefix}_events_total"),
            Kind::Counter,
            "Events by the name the log gives them, whatever the log level lets through.",
        );
        for (name, n) in crate::log::counts() {
            events.sample(&[("event", name)], n);
        }
    }

    /// What has been written.
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

/// The samples of one metric, written as they are added.
pub struct Family<'a> {
    text: &'a mut String,
    name: String,
}

impl Family<'_> {
    /// Writes one sample with these labels.
    pub fn sample(&mut self, labels: &[(&str, &str)], value: impl Display) -> &mut Self {
        self.text.push_str(&self.name);
        if !labels.is_empty() {
            self.text.push('{');
            for (i, (key, value)) in labels.iter().enumerate() {
                if i > 0 {
                    self.text.push(',');
                }
                let value = value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
                let _ = write!(self.text, "{key}=\"{value}\"");
            }
            self.text.push('}');
        }
        let _ = writeln!(self.text, " {value}");
        self
    }
}

/// What the relay counts as it works, for the metrics. A [`crate::Live`] holds one.
#[derive(Debug, Default)]
pub struct RelayStats {
    open: AtomicU64,
    to_server: AtomicU64,
    to_client: AtomicU64,
    refused_per_address: AtomicU64,
    refused_in_all: AtomicU64,
    refused_open_per_address: AtomicU64,
    refused_open_in_all: AtomicU64,
}

impl RelayStats {
    /// The WebSocket connections open now.
    pub fn open(&self) -> u64 {
        self.open.load(Ordering::Relaxed)
    }

    /// The bytes relayed from clients to their servers.
    pub fn to_server(&self) -> u64 {
        self.to_server.load(Ordering::Relaxed)
    }

    /// The bytes relayed from servers to their clients.
    pub fn to_client(&self) -> u64 {
        self.to_client.load(Ordering::Relaxed)
    }

    /// The connections dropped for going over a rate: from one address, and in all.
    pub fn refused(&self) -> (u64, u64) {
        (
            self.refused_per_address.load(Ordering::Relaxed),
            self.refused_in_all.load(Ordering::Relaxed),
        )
    }

    /// The connections dropped for going over a cap on open connections: from one address, and
    /// in all.
    pub fn refused_open(&self) -> (u64, u64) {
        (
            self.refused_open_per_address.load(Ordering::Relaxed),
            self.refused_open_in_all.load(Ordering::Relaxed),
        )
    }

    /// Counts a connection open until the result is dropped.
    pub(crate) fn opened(self: &Arc<Self>) -> Open {
        self.open.fetch_add(1, Ordering::Relaxed);
        Open(self.clone())
    }

    pub(crate) fn add_to_server(&self, n: usize) {
        self.to_server.fetch_add(n as u64, Ordering::Relaxed);
    }

    pub(crate) fn add_to_client(&self, n: usize) {
        self.to_client.fetch_add(n as u64, Ordering::Relaxed);
    }

    pub(crate) fn refuse(&self, why: crate::limits::Refusal) {
        use crate::limits::Refusal;
        let counter = match why {
            Refusal::Address(_) => &self.refused_per_address,
            Refusal::All(_) => &self.refused_in_all,
            Refusal::OpenAddress(_) => &self.refused_open_per_address,
            Refusal::OpenAll(_) => &self.refused_open_in_all,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// One open connection in [`RelayStats::open`].
pub(crate) struct Open(Arc<RelayStats>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::Refusal;

    #[test]
    fn writes_the_text_format() {
        let mut out = Exposition::default();
        out.family("x_bytes_total", Kind::Counter, "Bytes.\nTwo lines.")
            .sample(&[("direction", "in")], 3)
            .sample(&[("direction", "a\"b\\c\nd")], 4);
        out.family("x_open", Kind::Gauge, "Open.").sample(&[], 0);
        assert_eq!(
            out.as_str(),
            "# HELP x_bytes_total Bytes.\\nTwo lines.\n# TYPE x_bytes_total counter\n\
             x_bytes_total{direction=\"in\"} 3\n\
             x_bytes_total{direction=\"a\\\"b\\\\c\\nd\"} 4\n\
             # HELP x_open Open.\n# TYPE x_open gauge\nx_open 0\n"
        );
    }

    #[test]
    fn writes_the_version_and_the_events() {
        crate::event!(Debug, "metrics_test", {}, "counted");
        let mut out = Exposition::default();
        out.common("x");
        let text = out.as_str();
        assert!(text.contains(&format!("x_info{{version=\"{}\"}} 1\n", env!("CARGO_PKG_VERSION"))));
        assert!(text.contains("# TYPE x_events_total counter\n"));
        assert!(text.contains("x_events_total{event=\"metrics_test\"} "), "{text}");
    }

    #[test]
    fn counts_a_connection_until_it_closes() {
        let stats = Arc::new(RelayStats::default());
        let one = stats.opened();
        let two = stats.opened();
        assert_eq!(stats.open(), 2);
        drop(one);
        assert_eq!(stats.open(), 1);
        drop(two);
        assert_eq!(stats.open(), 0);
        stats.refuse(Refusal::Address(1));
        stats.refuse(Refusal::All(1));
        stats.refuse(Refusal::All(1));
        stats.refuse(Refusal::OpenAll(1));
        assert_eq!(stats.refused(), (1, 2));
        assert_eq!(stats.refused_open(), (0, 1));
    }
}
