//! The proxy's settings, from flags, `PGGATEWAY_*` variables and the TOML file `--config` names.
//! A flag wins over its variable, a variable over the file, and the file over the built-in
//! default. The file's shape and the reasons for it are in docs/decisions/gateway-config.md.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Parser, Subcommand};
use postgrejs_gateway_core::access::AccessTokens;
use postgrejs_gateway_core::client::ClientAddresses;
use postgrejs_gateway_core::duration::{parse as duration, print as print_duration};
use postgrejs_gateway_core::limits::Limits;
use postgrejs_gateway_core::log::{Format, Level};
use postgrejs_gateway_core::oidc::{self, IssuerSettings};
use postgrejs_gateway_core::pg_tls::PgTls;
use postgrejs_gateway_core::secret::{has_password, mask, readable_by_others, secret};
use postgrejs_gateway_core::{Origins, Upstreams, tls};
use postgrejs_gateway_protocol::keys::Keys;
use serde::{Deserialize, Serialize};

/// Connections the proxy holds open in all when `limits.connections` is not set.
pub const DEFAULT_CONNECTIONS: u32 = 10_000;
/// Connections the proxy holds open from one address when `limits.connections_per_address` is
/// not set.
pub const DEFAULT_CONNECTIONS_PER_ADDRESS: u32 = 256;
/* Without a cap one host can open sockets until the proxy has no file descriptor left, and
accept then fails for everyone. A relayed connection takes two descriptors, one to the client
and one to its server, so 10000 stays well under the `LimitNOFILE=65536` of the systemd unit
shipped in gateway/systemd. 256 is far more than one browser or one office behind NAT opens,
and a balancer that hides the client's address is counted per client once it names one. */

/// Relays the PostgreSQL wire protocol from WebSocket clients to PostgreSQL servers.
///
/// Every option can also be given as an environment variable, named in brackets after it, or in
/// the file --config names. A flag wins over its variable, and a variable over the file. A
/// variable or a file keeps a password in a URL out of the process list, where any user of the
/// machine can read a command line.
#[derive(Parser, Debug, Clone, Default)]
#[command(name = "postgrejs-gateway", version)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// A TOML configuration file. Only the file named here is read; the proxy searches nowhere.
    #[arg(long, value_name = "FILE", env = "PGGATEWAY_CONFIG")]
    pub config: Option<PathBuf>,

    /// Reads the configuration, reports every error in it, and exits without listening.
    #[arg(long, conflicts_with = "print_config")]
    pub check: bool,

    /// Prints the configuration in effect as TOML, with passwords replaced by ***, and exits.
    #[arg(long)]
    pub print_config: bool,

    /// Runs as a Windows service, under the Service Control Manager; install.ps1 registers the
    /// service with this flag. The log then goes to
    /// `%ProgramData%\postgrejs\logs\postgrejs-gateway.log` rather than to standard error. Windows only.
    #[arg(long, conflicts_with_all = ["check", "print_config"])]
    pub service: bool,

    /// Address to accept WebSocket connections on. Port 0 picks a free one; the address in use is
    /// printed to standard output as `listening on ws://<address>` (`wss://` with TLS).
    /// Default: 127.0.0.1:8080.
    #[arg(long, env = "PGGATEWAY_LISTEN")]
    pub listen: Option<String>,

    /// The PostgreSQL server sessions are relayed to, as host:port: the upstream without a
    /// database, which takes every database no other upstream in the file names.
    #[arg(long, env = "PGGATEWAY_UPSTREAM")]
    pub upstream: Option<String>,

    /// A web page origin allowed to connect, such as `https://app.example.com`. Repeat it for more
    /// than one, or give `*` to allow any page, for development only. Without it no browser can
    /// connect; clients that send no Origin header, which browsers always do, still can. The
    /// environment variable takes a comma-separated list.
    #[arg(
        long = "allow-origin",
        value_name = "ORIGIN",
        env = "PGGATEWAY_ALLOW_ORIGIN",
        value_delimiter = ','
    )]
    pub allow_origins: Option<Vec<String>>,

    /// A load balancer that may say who the client is: an address, or a network such as
    /// 10.0.0.0/8. Repeat it for more than one. Its connections' client address comes from
    /// X-Forwarded-For, or from a PROXY protocol header with --proxy-protocol. The environment
    /// variable takes a comma-separated list.
    #[arg(
        long = "trusted-proxy",
        value_name = "NETWORK",
        env = "PGGATEWAY_TRUSTED_PROXY",
        value_delimiter = ','
    )]
    pub trusted_proxies: Option<Vec<String>>,

    /// Connections from a --trusted-proxy start with a PROXY protocol header, version 1 or 2,
    /// which names the client. Without it, X-Forwarded-For does.
    #[arg(long, env = "PGGATEWAY_PROXY_PROTOCOL")]
    pub proxy_protocol: bool,

    /// PEM file with the certificate chain for wss://, the proxy's own certificate first.
    #[arg(long, value_name = "FILE", env = "PGGATEWAY_TLS_CERT")]
    pub tls_cert: Option<PathBuf>,

    /// PEM file with the private key for wss://.
    #[arg(long, value_name = "FILE", env = "PGGATEWAY_TLS_KEY")]
    pub tls_key: Option<PathBuf>,

    /// How often the certificate and key files, of wss:// and of the agents' listener, are read
    /// to see whether they were renewed. A renewed pair is served from the next connection on,
    /// with no SIGHUP. Default: 1m.
    #[arg(long, value_name = "DURATION", value_parser = duration, env = "PGGATEWAY_CERTIFICATE_CHECK_INTERVAL")]
    pub certificate_check_interval: Option<Duration>,

    /// How long a session token is accepted, such as 10m. Units: s, m, h. Default: 10m.
    #[arg(long, value_name = "DURATION", value_parser = duration, env = "PGGATEWAY_TOKEN_LIFETIME")]
    pub token_lifetime: Option<Duration>,

    /// How long after a token is issued its connection is sent a fresh one. Shorter than
    /// --token-lifetime. Default: 6m.
    #[arg(long, value_name = "DURATION", value_parser = duration, env = "PGGATEWAY_TOKEN_RENEWAL")]
    pub token_renewal: Option<Duration>,

    /// How long a session outlives its last connection. Default: 30m.
    #[arg(long, value_name = "DURATION", value_parser = duration, env = "PGGATEWAY_SESSION_IDLE")]
    pub session_idle: Option<Duration>,

    /// How long a session lives in all, counted from its login. Default: 12h.
    #[arg(long, value_name = "DURATION", value_parser = duration, env = "PGGATEWAY_SESSION_LIFETIME")]
    pub session_lifetime: Option<Duration>,

    /// The state database every proxy shares, as a postgres:// URL: a database of its own, never
    /// the one the proxy relays to. The proxy creates its schema there. Without it, sessions live
    /// in this proxy's memory, and only one instance may run.
    #[arg(long, value_name = "URL", env = "PGGATEWAY_STATE_URL", hide_env_values = true)]
    pub state_url: Option<String>,

    /// Certificates to check the state database's server against, in place of the system's.
    /// With it the certificate is always checked; without it, only under sslmode=require.
    #[arg(long, value_name = "FILE", env = "PGGATEWAY_STATE_CA_FILE")]
    pub state_ca_file: Option<PathBuf>,

    /// A postgres:// URL for the database --upstream relays to, as any role. With it the proxy
    /// reads pg_roles every --monitor-interval and ends the sessions of roles that can no longer
    /// log in: NOLOGIN, past VALID UNTIL, or dropped.
    #[arg(long, value_name = "URL", env = "PGGATEWAY_MONITOR_URL", hide_env_values = true)]
    pub monitor_url: Option<String>,

    /// Certificates to check every monitor URL's server against, in place of the system's. With
    /// it the certificate is always checked; without it, only under sslmode=require.
    #[arg(long, value_name = "FILE", env = "PGGATEWAY_MONITOR_CA_FILE")]
    pub monitor_ca_file: Option<PathBuf>,

    /// How often each upstream's monitor URL is read. Default: 1m.
    #[arg(long, value_name = "DURATION", value_parser = duration, env = "PGGATEWAY_MONITOR_INTERVAL")]
    pub monitor_interval: Option<Duration>,

    /// How each log line is written: text, a sentence per line, or json, an object per line.
    /// Default: text.
    #[arg(long, value_name = "FORMAT", value_parser = format, env = "PGGATEWAY_LOG_FORMAT")]
    pub log_format: Option<Format>,

    /// The least severe events written: error, warn, info or debug. Default: info.
    #[arg(long, value_name = "LEVEL", value_parser = level, env = "PGGATEWAY_LOG_LEVEL")]
    pub log_level: Option<Level>,

    /// Address to accept agents' tunnels on, such as 0.0.0.0:9443. Without it no agent can
    /// connect. It needs --registration-keys-file.
    #[arg(long, value_name = "ADDRESS", env = "PGGATEWAY_AGENTS_LISTEN")]
    pub agents_listen: Option<String>,

    /// The file of registration keys agents may connect with: one line per key, its SHA-256 in
    /// hex and the databases it may register (`*` for all). `postgrejs-gateway agent-key` makes
    /// a key and its line.
    #[arg(long, value_name = "FILE", env = "PGGATEWAY_REGISTRATION_KEYS_FILE")]
    pub registration_keys_file: Option<PathBuf>,

    /// The address agents reach this proxy's agents' listener at directly, such as
    /// 10.0.1.7:9443, when several proxies share a state database. Each proxy records it there,
    /// and every agent keeps a tunnel to every proxy so recorded. It needs --state-url.
    #[arg(long, value_name = "ADDRESS", env = "PGGATEWAY_AGENTS_ADVERTISE")]
    pub agents_advertise: Option<String>,

    /// PEM file with the certificate chain for the agents' listener.
    #[arg(long, value_name = "FILE", env = "PGGATEWAY_AGENTS_TLS_CERT")]
    pub agents_tls_cert: Option<PathBuf>,

    /// PEM file with the private key for the agents' listener.
    #[arg(long, value_name = "FILE", env = "PGGATEWAY_AGENTS_TLS_KEY")]
    pub agents_tls_key: Option<PathBuf>,

    /// Lets a login go on when the server lets it in without asking for a password. Without it
    /// such a login is refused with 28000, through an agent and to an upstream alike: a server
    /// that trusts the connection would let anyone in as any role.
    #[arg(long, env = "PGGATEWAY_ALLOW_PASSWORDLESS")]
    pub allow_passwordless: bool,

    /// The file of access tokens a login may present in place of a password: one line per token,
    /// its SHA-256 in hex, the role, the databases (`*` for all) and an optional last day.
    /// `postgrejs-gateway access-token` makes a token and its line. Such a login needs an agent
    /// that takes token logins. Default: none, and every access token is refused.
    #[arg(long, value_name = "FILE", env = "PGGATEWAY_ACCESS_TOKENS_FILE")]
    pub access_tokens_file: Option<PathBuf>,

    /// How many connections the proxy holds open from every address together, from accept to
    /// close. One more is dropped as soon as it is accepted. Default: 10000.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..), env = "PGGATEWAY_CONNECTIONS")]
    pub connections: Option<u32>,

    /// How many connections the proxy holds open from one address. Behind a balancer the client's
    /// address counts once the PROXY protocol header or X-Forwarded-For names it. Default: 256.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..), env = "PGGATEWAY_CONNECTIONS_PER_ADDRESS")]
    pub connections_per_address: Option<u32>,

    /// How many connections one role may hold open on this proxy, logins in progress included.
    /// One more is refused with 53300. Default: no limit.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..), env = "PGGATEWAY_CONNECTIONS_PER_ROLE")]
    pub connections_per_role: Option<u32>,

    /// How many new connections a second the proxy accepts from every address together, with a
    /// burst of as many. One more is dropped before its TLS handshake. Default: no limit.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..), env = "PGGATEWAY_HANDSHAKES_PER_SECOND")]
    pub handshakes_per_second: Option<u32>,

    /// How many new connections a second the proxy accepts from one address, with a burst of as
    /// many. Behind a load balancer every client has the balancer's address. Default: no limit.
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(1..),
        env = "PGGATEWAY_HANDSHAKES_PER_SECOND_PER_ADDRESS"
    )]
    pub handshakes_per_second_per_address: Option<u32>,

    /// Address to serve the metrics and health checks on, over plain HTTP: /metrics for
    /// Prometheus, /healthz and /readyz. Keep it off the internet, such as 127.0.0.1:9090 or an
    /// address inside the cluster. Port 0 picks a free one, printed as `metrics on http://<address>`.
    /// Default: none, and no metrics.
    #[arg(long, value_name = "ADDRESS", env = "PGGATEWAY_METRICS_LISTEN")]
    pub metrics_listen: Option<String>,
}

/// What the proxy can do besides relaying.
#[derive(Subcommand, Debug, Clone)]
pub enum Command {
    /// Prints a new registration key for an agent, then the line that admits it, for the
    /// registration key file. The key goes to the agent; the proxy needs only the line.
    AgentKey {
        /// The databases the key may register, or `*` for all.
        #[arg(required = true, value_name = "DATABASE")]
        databases: Vec<String>,
    },
    /// Prints a new access token that logs in as `role` without a password, then the line that
    /// admits it, for the access token file. The token goes to the application; the proxy needs
    /// only the line.
    AccessToken {
        /// The role the token logs in as.
        role: String,
        /// The databases it may log in to, or `*` for all.
        #[arg(required = true, value_name = "DATABASE")]
        databases: Vec<String>,
        /// When it stops working: a number of days, such as 90d, or the last day, such as
        /// 2027-03-07 (UTC). Default: never.
        #[arg(long, value_name = "WHEN")]
        expires: Option<String>,
    },
}

/// The settings in effect, after precedence and defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub listen: String,
    pub allow_origins: Vec<String>,
    /// Which balancers name the client, and how; a reload applies it.
    pub client_addresses: ClientAddresses,
    pub tls: Option<TlsFiles>,
    /// How often the certificate files are read to see whether they changed.
    pub certificate_check_interval: Duration,
    pub upstreams: Vec<Upstream>,
    pub token_lifetime: Duration,
    pub token_renewal: Duration,
    pub session_idle: Duration,
    pub session_lifetime: Duration,
    pub state_url: Option<String>,
    pub state_ca_file: Option<PathBuf>,
    pub monitor_interval: Duration,
    pub monitor_ca_file: Option<PathBuf>,
    pub log_format: Format,
    pub log_level: Level,
    pub agents: Option<AgentsSettings>,
    /// Whether a login the server lets in without a password may go on, for every upstream and
    /// agent. It is read from `[agents]`, where the risk is greatest.
    pub allow_passwordless: bool,
    /// The access token file, which a reload reads again.
    pub access_tokens_file: Option<PathBuf>,
    /// The identity providers whose tokens log in, from `[[access.oidc]]`.
    pub oidc: Vec<IssuerSettings>,
    /// The relay's limits, which a reload applies.
    pub limits: Limits,
    /// Where the metrics and health checks are served, when they are.
    pub metrics_listen: Option<String>,
}

/// The agents' listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentsSettings {
    pub listen: String,
    pub registration_keys_file: PathBuf,
    pub tls: Option<TlsFiles>,
    /// The address recorded in the state database for agents to reach this proxy at.
    pub advertise: Option<String>,
}

/// The certificate and key files for `wss://`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// One PostgreSQL server, the database it takes (`None`: every other one), and the URL its role
/// monitor reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    pub database: Option<String>,
    pub address: String,
    pub monitor_url: Option<String>,
}

impl Settings {
    /// The upstreams as the relay routes them.
    ///
    /// # Errors
    ///
    /// When two upstreams take the same database, or more than one takes no database.
    pub fn routes(&self) -> Result<Upstreams, String> {
        let mut routes = Upstreams::new();
        for u in &self.upstreams {
            routes.add(u.database.as_deref(), u.address.clone())?;
        }
        Ok(routes)
    }

    /// The settings as a configuration file, with every password replaced by `***`.
    pub fn to_toml(&self) -> String {
        let printed = Printed {
            version: 1,
            listen: PrintedListen {
                address: self.listen.clone(),
                allow_origins: self.allow_origins.clone(),
                trusted_proxies: self
                    .client_addresses
                    .trusted_proxies
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                proxy_protocol: self.client_addresses.proxy_protocol.then_some(true),
                tls: self.tls.as_ref().map(|t| PrintedTls {
                    cert: t.cert.display().to_string(),
                    key: t.key.display().to_string(),
                }),
            },
            certificates: (self.tls.is_some() || self.agents.as_ref().is_some_and(|a| a.tls.is_some())).then(|| {
                PrintedCertificates {
                    check_interval: print_duration(self.certificate_check_interval),
                }
            }),
            upstream: self
                .upstreams
                .iter()
                .map(|u| PrintedUpstream {
                    database: u.database.clone(),
                    address: u.address.clone(),
                    monitor_url: u.monitor_url.as_deref().map(mask),
                })
                .collect(),
            sessions: PrintedSessions {
                token_lifetime: print_duration(self.token_lifetime),
                token_renewal: print_duration(self.token_renewal),
                idle: print_duration(self.session_idle),
                lifetime: print_duration(self.session_lifetime),
            },
            state: self.state_url.as_deref().map(|url| PrintedState {
                url: mask(url),
                ca_file: self.state_ca_file.as_ref().map(|p| p.display().to_string()),
            }),
            monitor: PrintedMonitor {
                interval: print_duration(self.monitor_interval),
                ca_file: self.monitor_ca_file.as_ref().map(|p| p.display().to_string()),
            },
            log: PrintedLog {
                format: self.log_format.as_str(),
                level: self.log_level.as_str(),
            },
            limits: Some(PrintedLimits {
                connections: self.limits.connections,
                connections_per_address: self.limits.connections_per_address,
                connections_per_role: self.limits.connections_per_role,
                handshakes_per_second: self.limits.handshakes_per_second,
                handshakes_per_second_per_address: self.limits.handshakes_per_second_per_address,
            }),
            metrics: self
                .metrics_listen
                .as_ref()
                .map(|listen| PrintedMetrics { listen: listen.clone() }),
            access: (self.access_tokens_file.is_some() || !self.oidc.is_empty()).then(|| PrintedAccess {
                tokens_file: self.access_tokens_file.as_ref().map(|f| f.display().to_string()),
                oidc: self
                    .oidc
                    .iter()
                    .map(|o| PrintedOidc {
                        issuer: o.issuer.clone(),
                        audience: o.audience.clone(),
                        role_claim: o.role_claim.clone(),
                        roles: o.roles.clone(),
                        databases: o.databases.clone().unwrap_or_else(|| vec!["*".to_string()]),
                        ca_file: o.ca_file.as_ref().map(|p| p.display().to_string()),
                    })
                    .collect(),
            }),
            agents: (self.agents.is_some() || self.allow_passwordless).then(|| {
                let a = self.agents.as_ref();
                PrintedAgents {
                    listen: a.map(|a| a.listen.clone()),
                    advertise: a.and_then(|a| a.advertise.clone()),
                    registration_keys_file: a.map(|a| a.registration_keys_file.display().to_string()),
                    allow_passwordless: self.allow_passwordless.then_some(true),
                    tls: a.and_then(|a| a.tls.as_ref()).map(|t| PrintedTls {
                        cert: t.cert.display().to_string(),
                        key: t.key.display().to_string(),
                    }),
                }
            }),
        };
        toml::to_string(&printed).expect("plain strings and tables serialize")
    }

    /// The settings that differ from `old` and only take effect after a restart, by their name in
    /// the file.
    pub fn needs_restart(&self, old: &Settings) -> Vec<&'static str> {
        let mut changed = Vec::new();
        if self.listen != old.listen {
            changed.push("listen.address");
        }
        if self.tls.is_some() != old.tls.is_some() {
            changed.push("listen.tls");
        }
        if self.upstreams != old.upstreams {
            changed.push("upstream");
        }
        if (
            self.token_lifetime,
            self.token_renewal,
            self.session_idle,
            self.session_lifetime,
        ) != (
            old.token_lifetime,
            old.token_renewal,
            old.session_idle,
            old.session_lifetime,
        ) {
            changed.push("sessions");
        }
        if (&self.state_url, &self.state_ca_file) != (&old.state_url, &old.state_ca_file) {
            changed.push("state");
        }
        if self.monitor_ca_file != old.monitor_ca_file {
            changed.push("monitor.ca_file");
        }
        if self.log_format != old.log_format {
            changed.push("log.format");
        }
        let agents_listen = |s: &Settings| s.agents.as_ref().map(|a| (a.listen.clone(), a.tls.is_some()));
        if agents_listen(self) != agents_listen(old) {
            changed.push("agents.listen");
        }
        let advertise = |s: &Settings| s.agents.as_ref().and_then(|a| a.advertise.clone());
        if advertise(self) != advertise(old) {
            changed.push("agents.advertise");
        }
        if self.allow_passwordless != old.allow_passwordless {
            changed.push("agents.allow_passwordless");
        }
        if self.metrics_listen != old.metrics_listen {
            changed.push("metrics.listen");
        }
        if self.oidc != old.oidc {
            changed.push("access.oidc");
        }
        changed
    }
}

/// Reads the file `args` names, if any, and merges it under `args`.
///
/// # Errors
///
/// Every error found, each a line naming the setting and, for the file's, the file.
pub fn load(args: &Args) -> Result<Settings, Vec<String>> {
    let mut errors = Vec::new();
    let file = match &args.config {
        Some(path) => read_file(path, &mut errors)?,
        None => File::default(),
    };
    let at = |key: &str| match &args.config {
        Some(path) => format!("{key} in {}", path.display()),
        None => key.to_string(),
    };
    let mut file_duration = |key: &str, value: Option<&String>| -> Option<Duration> {
        value.and_then(|v| match duration(v) {
            Ok(d) => Some(d),
            Err(e) => {
                errors.push(format!("{}: {e}", at(key)));
                None
            }
        })
    };
    let token_lifetime = args
        .token_lifetime
        .or_else(|| file_duration("sessions.token_lifetime", file.sessions.token_lifetime.as_ref()))
        .unwrap_or(Duration::from_secs(600));
    let token_renewal = args
        .token_renewal
        .or_else(|| file_duration("sessions.token_renewal", file.sessions.token_renewal.as_ref()))
        .unwrap_or(Duration::from_secs(360));
    let session_idle = args
        .session_idle
        .or_else(|| file_duration("sessions.idle", file.sessions.idle.as_ref()))
        .unwrap_or(Duration::from_secs(1800));
    let session_lifetime = args
        .session_lifetime
        .or_else(|| file_duration("sessions.lifetime", file.sessions.lifetime.as_ref()))
        .unwrap_or(Duration::from_secs(43_200));
    let certificate_check_interval = args
        .certificate_check_interval
        .or_else(|| file_duration("certificates.check_interval", file.certificates.check_interval.as_ref()))
        .unwrap_or(Duration::from_secs(60));
    let monitor_interval = args
        .monitor_interval
        .or_else(|| file_duration("monitor.interval", file.monitor.interval.as_ref()))
        .unwrap_or(Duration::from_secs(60));
    if token_renewal >= token_lifetime {
        errors.push("the token renewal must be shorter than the token lifetime".to_string());
    }

    let log_format = args.log_format.or_else(|| {
        file.log.format.as_deref().and_then(|f| {
            f.parse()
                .map_err(|e| errors.push(format!("{}: {e}", at("log.format"))))
                .ok()
        })
    });
    let log_level = args.log_level.or_else(|| {
        file.log.level.as_deref().and_then(|l| {
            l.parse()
                .map_err(|e| errors.push(format!("{}: {e}", at("log.level"))))
                .ok()
        })
    });

    let allow_origins = args
        .allow_origins
        .clone()
        .or(file.listen.allow_origins.clone())
        .unwrap_or_default();
    if let Err(e) = Origins::new(&allow_origins) {
        errors.push(format!("allow_origins: {e}"));
    }

    let named_proxies = args.trusted_proxies.as_ref().or(file.listen.trusted_proxies.as_ref());
    let mut trusted_proxies = Vec::new();
    for text in named_proxies.into_iter().flatten() {
        match text.trim().parse() {
            Ok(network) => trusted_proxies.push(network),
            Err(e) => errors.push(format!("{}: {e}", at("listen.trusted_proxies"))),
        }
    }
    let proxy_protocol = args.proxy_protocol || file.listen.proxy_protocol.unwrap_or(false);
    if proxy_protocol && named_proxies.is_none_or(Vec::is_empty) {
        errors.push(format!(
            "{} needs listen.trusted_proxies: only the balancers named there send the header",
            at("listen.proxy_protocol")
        ));
    }
    let client_addresses = ClientAddresses {
        trusted_proxies,
        proxy_protocol,
    };

    let file_tls = file.listen.tls.as_ref();
    let cert = args.tls_cert.clone().or(file_tls.map(|t| t.cert.clone()));
    let key = args.tls_key.clone().or(file_tls.map(|t| t.key.clone()));
    let tls = match (cert, key) {
        (Some(cert), Some(key)) => {
            if let Err(e) = tls::server_config(&cert, &key) {
                errors.push(format!("TLS: {e}"));
            }
            Some(TlsFiles { cert, key })
        }
        (None, None) => None,
        _ => {
            errors.push("a TLS certificate needs its key, and a key its certificate".to_string());
            None
        }
    };

    let mut upstreams = Vec::new();
    for (i, u) in file.upstreams.iter().enumerate() {
        let key = format!("upstream[{i}].monitor_url");
        let monitor_url = secret(
            u.monitor_url.as_ref(),
            u.monitor_url_file.as_deref(),
            &at(&key),
            &mut errors,
        );
        upstreams.push(Upstream {
            database: u.database.clone(),
            address: u.address.clone(),
            monitor_url,
        });
    }
    if args.upstream.is_some() || args.monitor_url.is_some() {
        let i = match upstreams.iter().position(|u| u.database.is_none()) {
            Some(i) => Some(i),
            None => match &args.upstream {
                Some(address) => {
                    upstreams.push(Upstream {
                        database: None,
                        address: address.clone(),
                        monitor_url: None,
                    });
                    Some(upstreams.len() - 1)
                }
                None => None,
            },
        };
        match i {
            Some(i) => {
                if let Some(address) = &args.upstream {
                    upstreams[i].address = address.clone();
                }
                if let Some(url) = &args.monitor_url {
                    upstreams[i].monitor_url = Some(url.clone());
                }
            }
            None => errors.push(
                "--monitor-url is for the upstream without a database, and there is none: give --upstream too".into(),
            ),
        }
    }
    let file_agents = file.agents.as_ref();
    let agents_listen = args
        .agents_listen
        .clone()
        .or(file_agents.and_then(|a| a.listen.clone()));
    let keys_file = args
        .registration_keys_file
        .clone()
        .or(file_agents.and_then(|a| a.registration_keys_file.clone()));
    let advertise = args
        .agents_advertise
        .clone()
        .or(file_agents.and_then(|a| a.advertise.clone()));
    if let Some(address) = &advertise
        && let Err(e) = check_address(address)
    {
        errors.push(format!("{}: {e}", at("agents.advertise")));
    }
    let agents_tls = {
        let file_tls = file_agents.and_then(|a| a.tls.as_ref());
        let cert = args.agents_tls_cert.clone().or(file_tls.map(|t| t.cert.clone()));
        let key = args.agents_tls_key.clone().or(file_tls.map(|t| t.key.clone()));
        match (cert, key) {
            (Some(cert), Some(key)) => {
                if let Err(e) = tls::server_config(&cert, &key) {
                    errors.push(format!("agents' TLS: {e}"));
                }
                Some(TlsFiles { cert, key })
            }
            (None, None) => None,
            _ => {
                errors.push("the agents' TLS certificate needs its key, and the key its certificate".to_string());
                None
            }
        }
    };
    let access_tokens_file = args
        .access_tokens_file
        .clone()
        .or(file.access.as_ref().and_then(|a| a.tokens_file.clone()));
    if let Some(path) = &access_tokens_file
        && let Err(e) = read_access_tokens(path)
    {
        errors.extend(e);
    }
    let oidc = read_oidc(file.access.as_ref().map_or(&[][..], |a| &a.oidc), &at, &mut errors);
    let agents = match (agents_listen, keys_file) {
        (Some(listen), Some(registration_keys_file)) => {
            if let Err(e) = read_keys(&registration_keys_file) {
                errors.extend(e);
            }
            Some(AgentsSettings {
                listen,
                registration_keys_file,
                tls: agents_tls,
                advertise: advertise.clone(),
            })
        }
        (None, None) => {
            if agents_tls.is_some() {
                errors.push("the agents' TLS certificate is set, but there is no agents' listener".to_string());
            }
            if advertise.is_some() {
                errors.push("agents.advertise is set, but there is no agents' listener".to_string());
            }
            None
        }
        (Some(_), None) => {
            errors.push("the agents' listener needs a registration key file".to_string());
            None
        }
        (None, Some(_)) => {
            errors.push("a registration key file is set, but there is no agents' listener".to_string());
            None
        }
    };
    if upstreams.is_empty() && agents.is_none() {
        errors.push(
            "no upstream: pass --upstream, add an [[upstream]] to the configuration file, or let agents connect"
                .to_string(),
        );
    }

    let state_url = match &args.state_url {
        Some(url) => Some(url.clone()),
        None => file
            .state
            .as_ref()
            .and_then(|s| secret(s.url.as_ref(), s.url_file.as_deref(), &at("state.url"), &mut errors)),
    };
    if advertise.is_some() && state_url.is_none() {
        errors.push(
            "agents.advertise needs a state database (--state-url): the proxies find each other there".to_string(),
        );
    }
    let state_ca_file = args
        .state_ca_file
        .clone()
        .or_else(|| file.state.as_ref().and_then(|s| s.ca_file.clone()));
    let monitor_ca_file = args.monitor_ca_file.clone().or(file.monitor.ca_file.clone());
    let mut checked_ca = Vec::new();
    for (name, url, ca_key, ca_file) in std::iter::once(("state URL", &state_url, "state.ca_file", &state_ca_file))
        .chain(
            upstreams
                .iter()
                .map(|u| ("monitor URL", &u.monitor_url, "monitor.ca_file", &monitor_ca_file)),
        )
    {
        let Some(url) = url else { continue };
        match url.parse::<tokio_postgres::Config>() {
            Ok(config) => {
                if let Err(e) = PgTls::new(&config, ca_file.as_deref()) {
                    let line = format!("{}: {e}", at(ca_key));
                    // Every upstream shares the monitors' file: say what is wrong with it once.
                    if !checked_ca.contains(&line) {
                        checked_ca.push(line.clone());
                        errors.push(line);
                    }
                }
            }
            Err(e) => errors.push(format!("{name} {}: {e}", mask(url))),
        }
    }

    let file_limits = file.limits.as_ref();
    let mut limit = |flag: Option<u32>, key: &str, value: Option<u32>| match flag.or(value) {
        Some(0) => {
            errors.push(format!("{}: 0 refuses everything; leave it out for no limit", at(key)));
            None
        }
        n => n,
    };
    let limits = Limits {
        connections: limit(
            args.connections,
            "limits.connections",
            file_limits.and_then(|l| l.connections),
        )
        .or(Some(DEFAULT_CONNECTIONS)),
        connections_per_address: limit(
            args.connections_per_address,
            "limits.connections_per_address",
            file_limits.and_then(|l| l.connections_per_address),
        )
        .or(Some(DEFAULT_CONNECTIONS_PER_ADDRESS)),
        connections_per_role: limit(
            args.connections_per_role,
            "limits.connections_per_role",
            file_limits.and_then(|l| l.connections_per_role),
        ),
        handshakes_per_second: limit(
            args.handshakes_per_second,
            "limits.handshakes_per_second",
            file_limits.and_then(|l| l.handshakes_per_second),
        ),
        handshakes_per_second_per_address: limit(
            args.handshakes_per_second_per_address,
            "limits.handshakes_per_second_per_address",
            file_limits.and_then(|l| l.handshakes_per_second_per_address),
        ),
    };

    let settings = Settings {
        listen: args
            .listen
            .clone()
            .or(file.listen.address.clone())
            .unwrap_or_else(|| "127.0.0.1:8080".to_string()),
        allow_origins,
        client_addresses,
        tls,
        certificate_check_interval,
        upstreams,
        token_lifetime,
        token_renewal,
        session_idle,
        session_lifetime,
        state_url,
        state_ca_file,
        monitor_interval,
        monitor_ca_file,
        log_format: log_format.unwrap_or(Format::Text),
        log_level: log_level.unwrap_or(Level::Info),
        agents,
        allow_passwordless: args.allow_passwordless || file_agents.and_then(|a| a.allow_passwordless).unwrap_or(false),
        access_tokens_file,
        oidc,
        limits,
        metrics_listen: args
            .metrics_listen
            .clone()
            .or_else(|| file.metrics.as_ref().and_then(|m| m.listen.clone())),
    };
    if let Err(e) = settings.routes() {
        errors.push(e);
    }
    if errors.is_empty() { Ok(settings) } else { Err(errors) }
}

/// Reads a registration key file.
///
/// # Errors
///
/// When it cannot be read, or a line is wrong, each error naming the file.
pub fn read_keys(path: &Path) -> Result<Keys, Vec<String>> {
    let text = std::fs::read_to_string(path).map_err(|e| vec![format!("cannot read {}: {e}", path.display())])?;
    Keys::parse(&text).map_err(|errors| errors.into_iter().map(|e| format!("{}: {e}", path.display())).collect())
}

/// Checks the `[[access.oidc]]` blocks and turns them into the relay's settings, adding to
/// `errors` what is wrong with each.
fn read_oidc(sections: &[OidcSection], at: &dyn Fn(&str) -> String, errors: &mut Vec<String>) -> Vec<IssuerSettings> {
    let mut out: Vec<IssuerSettings> = Vec::new();
    for (i, o) in sections.iter().enumerate() {
        let key = |field: &str| at(&format!("access.oidc[{i}].{field}"));
        let plain_here = o
            .issuer
            .strip_prefix("http://")
            .and_then(|rest| rest.split(['/', '?']).next())
            .and_then(|authority| authority.rsplit_once(':').map_or(Some(authority), |(h, _)| Some(h)))
            .is_some_and(oidc::loopback);
        if !o.issuer.starts_with("https://") && !plain_here {
            errors.push(format!("{}: {} is not https://", key("issuer"), o.issuer));
        }
        if out.iter().any(|p| p.issuer == o.issuer) {
            errors.push(format!("{}: {} is in an earlier block", key("issuer"), o.issuer));
        }
        if o.audience.is_empty() {
            errors.push(format!("{}: is empty", key("audience")));
        }
        if o.roles.is_empty() || o.roles.iter().any(String::is_empty) {
            errors.push(format!(
                "{}: name the roles a token may log in as, such as [\"shop_*\"]",
                key("roles")
            ));
        }
        let databases = match o.databases.as_slice() {
            [all] if all == "*" => None,
            names if names.is_empty() || names.iter().any(|n| n.is_empty() || n == "*") => {
                errors.push(format!(
                    "{}: name the databases, or write [\"*\"] alone for every one",
                    key("databases")
                ));
                None
            }
            names => Some(names.to_vec()),
        };
        if let Some(path) = &o.ca_file
            && let Err(e) = postgrejs_gateway_core::pg_tls::ca_roots(path)
        {
            errors.push(format!("{}: {e}", key("ca_file")));
        }
        out.push(IssuerSettings {
            issuer: o.issuer.clone(),
            audience: o.audience.clone(),
            role_claim: o.role_claim.clone().unwrap_or_else(|| "sub".to_string()),
            roles: o.roles.clone(),
            databases,
            ca_file: o.ca_file.clone(),
        });
    }
    out
}

/// Reads an access token file.
///
/// # Errors
///
/// When it cannot be read, or a line is wrong, each error naming the file.
pub fn read_access_tokens(path: &Path) -> Result<AccessTokens, Vec<String>> {
    let text = std::fs::read_to_string(path).map_err(|e| vec![format!("cannot read {}: {e}", path.display())])?;
    AccessTokens::parse(&text)
        .map_err(|errors| errors.into_iter().map(|e| format!("{}: {e}", path.display())).collect())
}

/// Checks that `address` is a host and a port, such as `10.0.1.7:9443` or `[fd00::7]:9443`.
fn check_address(address: &str) -> Result<(), String> {
    let (host, port) = address
        .rsplit_once(':')
        .ok_or_else(|| format!("{address} is not host:port, such as 10.0.1.7:9443"))?;
    if host.is_empty() || host == "[]" {
        return Err(format!("{address} names no host"));
    }
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        return Err(format!(
            "{address}: write an IPv6 address in brackets, such as [fd00::7]:9443"
        ));
    }
    match port.parse::<u16>() {
        Ok(port) if port > 0 => Ok(()),
        _ => Err(format!("{address} is not host:port: {port} is not a port")),
    }
}

fn format(text: &str) -> Result<Format, String> {
    text.parse()
}

fn level(text: &str) -> Result<Level, String> {
    text.parse()
}

/// Reads the configuration file, adding to `errors` what is wrong with it beyond its syntax.
///
/// # Errors
///
/// When it cannot be read or is not TOML of the expected shape: nothing more can be checked then.
fn read_file(path: &Path, errors: &mut Vec<String>) -> Result<File, Vec<String>> {
    let text = std::fs::read_to_string(path).map_err(|e| vec![format!("cannot read {}: {e}", path.display())])?;
    let file: File = toml::from_str(&text).map_err(|e| vec![format!("{}: {e}", path.display())])?;
    match file.version {
        Some(1) => {}
        Some(v) => errors.push(format!(
            "{}: version {v} is newer than this proxy reads; it reads version 1",
            path.display()
        )),
        None => errors.push(format!("{}: version = 1 is missing", path.display())),
    }
    let inline_passwords = file
        .state
        .iter()
        .filter_map(|s| s.url.as_deref())
        .chain(file.upstreams.iter().filter_map(|u| u.monitor_url.as_deref()))
        .any(has_password);
    if inline_passwords && readable_by_others(path) {
        errors.push(format!(
            "{} holds a password and other users can read it: chmod 600 it, or move the URL to a url_file",
            path.display()
        ));
    }
    Ok(file)
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct File {
    version: Option<i64>,
    #[serde(default)]
    listen: ListenSection,
    #[serde(default)]
    certificates: CertificatesSection,
    #[serde(default, rename = "upstream")]
    upstreams: Vec<UpstreamSection>,
    #[serde(default)]
    sessions: SessionsSection,
    state: Option<StateSection>,
    #[serde(default)]
    monitor: MonitorSection,
    #[serde(default)]
    log: LogSection,
    agents: Option<AgentsSection>,
    access: Option<AccessSection>,
    limits: Option<LimitsSection>,
    metrics: Option<MetricsSection>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct AccessSection {
    tokens_file: Option<PathBuf>,
    #[serde(default)]
    oidc: Vec<OidcSection>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct OidcSection {
    issuer: String,
    audience: String,
    role_claim: Option<String>,
    roles: Vec<String>,
    databases: Vec<String>,
    ca_file: Option<PathBuf>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct ListenSection {
    address: Option<String>,
    allow_origins: Option<Vec<String>>,
    trusted_proxies: Option<Vec<String>>,
    proxy_protocol: Option<bool>,
    tls: Option<TlsSection>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct CertificatesSection {
    check_interval: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct TlsSection {
    cert: PathBuf,
    key: PathBuf,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct UpstreamSection {
    database: Option<String>,
    address: String,
    monitor_url: Option<String>,
    monitor_url_file: Option<PathBuf>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct SessionsSection {
    token_lifetime: Option<String>,
    token_renewal: Option<String>,
    idle: Option<String>,
    lifetime: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct StateSection {
    url: Option<String>,
    url_file: Option<PathBuf>,
    ca_file: Option<PathBuf>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct MonitorSection {
    interval: Option<String>,
    ca_file: Option<PathBuf>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct AgentsSection {
    listen: Option<String>,
    advertise: Option<String>,
    registration_keys_file: Option<PathBuf>,
    allow_passwordless: Option<bool>,
    tls: Option<TlsSection>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct LimitsSection {
    connections: Option<u32>,
    connections_per_address: Option<u32>,
    connections_per_role: Option<u32>,
    handshakes_per_second: Option<u32>,
    handshakes_per_second_per_address: Option<u32>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct MetricsSection {
    listen: Option<String>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct LogSection {
    format: Option<String>,
    level: Option<String>,
}

#[derive(Serialize)]
struct Printed {
    version: u32,
    listen: PrintedListen,
    #[serde(skip_serializing_if = "Option::is_none")]
    certificates: Option<PrintedCertificates>,
    upstream: Vec<PrintedUpstream>,
    sessions: PrintedSessions,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<PrintedState>,
    monitor: PrintedMonitor,
    log: PrintedLog,
    #[serde(skip_serializing_if = "Option::is_none")]
    agents: Option<PrintedAgents>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access: Option<PrintedAccess>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limits: Option<PrintedLimits>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metrics: Option<PrintedMetrics>,
}

#[derive(Serialize)]
struct PrintedAccess {
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens_file: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    oidc: Vec<PrintedOidc>,
}

#[derive(Serialize)]
struct PrintedOidc {
    issuer: String,
    audience: String,
    role_claim: String,
    roles: Vec<String>,
    databases: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ca_file: Option<String>,
}

#[derive(Serialize)]
struct PrintedMetrics {
    listen: String,
}

#[derive(Serialize)]
struct PrintedLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    connections: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    connections_per_address: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    connections_per_role: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    handshakes_per_second: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    handshakes_per_second_per_address: Option<u32>,
}

#[derive(Serialize)]
struct PrintedAgents {
    #[serde(skip_serializing_if = "Option::is_none")]
    listen: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    advertise: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    registration_keys_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_passwordless: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tls: Option<PrintedTls>,
}

#[derive(Serialize)]
struct PrintedListen {
    address: String,
    allow_origins: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    trusted_proxies: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy_protocol: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tls: Option<PrintedTls>,
}

#[derive(Serialize)]
struct PrintedCertificates {
    check_interval: String,
}

#[derive(Serialize)]
struct PrintedTls {
    cert: String,
    key: String,
}

#[derive(Serialize)]
struct PrintedUpstream {
    #[serde(skip_serializing_if = "Option::is_none")]
    database: Option<String>,
    address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    monitor_url: Option<String>,
}

#[derive(Serialize)]
struct PrintedSessions {
    token_lifetime: String,
    token_renewal: String,
    idle: String,
    lifetime: String,
}

#[derive(Serialize)]
struct PrintedState {
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ca_file: Option<String>,
}

#[derive(Serialize)]
struct PrintedMonitor {
    interval: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ca_file: Option<String>,
}

#[derive(Serialize)]
struct PrintedLog {
    format: &'static str,
    level: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes `text` to a file of this test's own and returns its path, readable by its owner
    /// only.
    fn file(name: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("postgrejs-gateway-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        chmod(&path, 0o600);
        path
    }

    #[cfg(unix)]
    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(not(unix))]
    fn chmod(_: &Path, _: u32) {}

    fn with_file(path: PathBuf) -> Args {
        Args {
            config: Some(path),
            ..Args::default()
        }
    }

    #[test]
    fn reads_durations() {
        assert_eq!(duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(duration("10m"), Ok(Duration::from_secs(600)));
        assert_eq!(duration("12h"), Ok(Duration::from_secs(43_200)));
        for bad in ["", "10", "m", "0s", "5d", "1.5h"] {
            assert!(duration(bad).is_err(), "{bad}");
        }
        assert_eq!(print_duration(Duration::from_secs(90)), "90s");
        assert_eq!(print_duration(Duration::from_secs(600)), "10m");
        assert_eq!(print_duration(Duration::from_secs(7200)), "2h");
    }

    #[test]
    fn takes_the_defaults_with_only_an_upstream() {
        let args = Args {
            upstream: Some("db:5432".into()),
            ..Args::default()
        };
        let s = load(&args).unwrap();
        assert_eq!(s.listen, "127.0.0.1:8080");
        assert!(s.allow_origins.is_empty() && s.tls.is_none() && s.state_url.is_none());
        assert_eq!(
            s.upstreams,
            [Upstream {
                database: None,
                address: "db:5432".into(),
                monitor_url: None
            }]
        );
        assert_eq!(
            (s.token_lifetime, s.token_renewal, s.session_idle, s.session_lifetime),
            (
                Duration::from_secs(600),
                Duration::from_secs(360),
                Duration::from_secs(1800),
                Duration::from_secs(43_200)
            )
        );
        assert_eq!(s.monitor_interval, Duration::from_secs(60));
        assert_eq!((s.log_format, s.log_level), (Format::Text, Level::Info));
    }

    #[test]
    fn reads_every_setting_from_the_file() {
        let url_file = file("monitor-url", "postgres://m:pw@a/accounting\n");
        let path = file(
            "full.toml",
            &format!(
                r#"
version = 1
[listen]
address = "0.0.0.0:9000"
allow_origins = ["https://app.example.com"]

[[upstream]]
database = "accounting"
address = "a:5432"
monitor_url_file = "{}"

[[upstream]]
address = "b:5432"
monitor_url = "postgres://m@b/postgres"

[sessions]
token_lifetime = "20m"
token_renewal = "5m"
idle = "1h"
lifetime = "24h"

[state]
url = "postgres://s@state/gateway"

[monitor]
interval = "30s"

[log]
format = "json"
level = "debug"
"#,
                url_file.display()
            ),
        );
        let s = load(&with_file(path)).unwrap();
        assert_eq!(s.listen, "0.0.0.0:9000");
        assert_eq!(s.allow_origins, ["https://app.example.com"]);
        assert_eq!(
            s.upstreams[0].monitor_url.as_deref(),
            Some("postgres://m:pw@a/accounting")
        );
        assert_eq!(s.upstreams[1].database, None);
        let routes = s.routes().unwrap();
        assert_eq!(routes.route("accounting"), Some("a:5432"));
        assert_eq!(routes.route("shop"), Some("b:5432"));
        assert_eq!(s.token_lifetime, Duration::from_secs(1200));
        assert_eq!(s.session_lifetime, Duration::from_secs(86_400));
        assert_eq!(s.state_url.as_deref(), Some("postgres://s@state/gateway"));
        assert_eq!(s.monitor_interval, Duration::from_secs(30));
        assert_eq!((s.log_format, s.log_level), (Format::Json, Level::Debug));

        // What --print-config writes reads back as the same settings, passwords aside.
        let printed = s.to_toml();
        assert!(printed.contains("postgres://m:***@a/accounting"), "{printed}");
        assert!(!printed.contains("pw@"), "{printed}");
        let again = load(&with_file(file("printed.toml", &printed.replace(":***@", ":pw@")))).unwrap();
        assert_eq!(again, s);
    }

    /// A flag or variable (clap has merged the two by now) wins over the file; the file over the
    /// default. A flag fills the upstream without a database.
    #[test]
    fn puts_flags_over_the_file() {
        let path = file(
            "over.toml",
            r#"
version = 1
listen.address = "0.0.0.0:9000"
sessions.idle = "1h"
[[upstream]]
database = "accounting"
address = "a:5432"
[[upstream]]
address = "b:5432"
"#,
        );
        let args = Args {
            listen: Some("127.0.0.1:0".into()),
            upstream: Some("c:5432".into()),
            monitor_url: Some("postgres://m@c/postgres".into()),
            ..with_file(path)
        };
        let s = load(&args).unwrap();
        assert_eq!(s.listen, "127.0.0.1:0");
        assert_eq!(s.session_idle, Duration::from_secs(3600));
        assert_eq!(s.upstreams.len(), 2);
        assert_eq!(s.upstreams[1].address, "c:5432");
        assert_eq!(s.upstreams[1].monitor_url.as_deref(), Some("postgres://m@c/postgres"));

        // No upstream without a database in the file: --upstream adds one.
        let path = file(
            "named.toml",
            "version = 1\n[[upstream]]\ndatabase = \"a\"\naddress = \"a:1\"\n",
        );
        let args = Args {
            upstream: Some("c:5432".into()),
            ..with_file(path.clone())
        };
        assert_eq!(load(&args).unwrap().upstreams.len(), 2);
        let args = Args {
            monitor_url: Some("postgres://m@c/postgres".into()),
            ..with_file(path)
        };
        let errors = load(&args).unwrap_err();
        assert!(errors[0].contains("--monitor-url"), "{errors:?}");
    }

    #[test]
    fn reports_every_error_at_once() {
        let path = file(
            "errors.toml",
            r#"
version = 1
listen.allow_origins = ["app.example.com"]
sessions.idle = "5d"
log.level = "loud"
[[upstream]]
address = "a:1"
[[upstream]]
address = "b:1"
[state]
url = "postgres://s@state/gateway"
url_file = "/nowhere"
"#,
        );
        let errors = load(&with_file(path.clone())).unwrap_err();
        let all = errors.join("\n");
        for expected in [
            "sessions.idle in ",
            "log.level in ",
            "allow_origins: ",
            "state.url in ",
            "more than one upstream has no database",
        ] {
            assert!(all.contains(expected), "{expected} in {all}");
        }
        assert!(all.contains(&path.display().to_string()), "{all}");
    }

    #[test]
    fn refuses_what_it_cannot_read() {
        let missing = std::env::temp_dir().join("postgrejs-gateway-no-such-file.toml");
        assert!(load(&with_file(missing)).unwrap_err()[0].contains("cannot read"));

        let typo = load(&with_file(file("typo.toml", "version = 1\n[listen]\nadress = \"x\"\n"))).unwrap_err();
        assert!(typo[0].contains("adress"), "{typo:?}");

        let newer = load(&with_file(file("newer.toml", "version = 2\n"))).unwrap_err();
        assert!(newer[0].contains("version 2 is newer"), "{newer:?}");
        let none = load(&with_file(file("none.toml", "[[upstream]]\naddress = \"a:1\"\n"))).unwrap_err();
        assert!(none[0].contains("version = 1 is missing"), "{none:?}");

        let metrics = load(&with_file(file("metrics.toml", "version = 1\n[metrics]\nx = 1\n"))).unwrap_err();
        assert!(metrics[0].contains("unknown field `x`"), "{metrics:?}");
    }

    #[test]
    fn reads_the_metrics_address() {
        let path = file(
            "metrics-listen.toml",
            "version = 1\n[[upstream]]\naddress = \"a:1\"\n[metrics]\nlisten = \"127.0.0.1:9090\"\n",
        );
        let s = load(&with_file(path.clone())).unwrap();
        assert_eq!(s.metrics_listen.as_deref(), Some("127.0.0.1:9090"));
        assert!(
            s.to_toml().contains("[metrics]\nlisten = \"127.0.0.1:9090\"\n"),
            "{}",
            s.to_toml()
        );
        let flag = load(&Args {
            metrics_listen: Some("0.0.0.0:9100".into()),
            ..with_file(path)
        })
        .unwrap();
        assert_eq!(flag.metrics_listen.as_deref(), Some("0.0.0.0:9100"));
        assert_eq!(flag.needs_restart(&s), vec!["metrics.listen"]);

        let none = load(&with_file(file(
            "no-metrics.toml",
            "version = 1\n[[upstream]]\naddress = \"a:1\"\n",
        )))
        .unwrap();
        assert_eq!(none.metrics_listen, None);
        assert!(!none.to_toml().contains("[metrics]"));
    }

    #[test]
    fn reads_how_often_the_certificates_are_checked() {
        let path = file(
            "certificates.toml",
            "version = 1\n[[upstream]]\naddress = \"a:1\"\n[certificates]\ncheck_interval = \"5m\"\n",
        );
        let s = load(&with_file(path.clone())).unwrap();
        assert_eq!(s.certificate_check_interval, Duration::from_secs(300));
        // Printed only where there is a certificate to check.
        assert!(!s.to_toml().contains("[certificates]"));
        let mut with_tls = s.clone();
        with_tls.tls = Some(TlsFiles {
            cert: "c".into(),
            key: "k".into(),
        });
        assert!(with_tls.to_toml().contains("[certificates]\ncheck_interval = \"5m\"\n"));
        let mut next = s.clone();
        next.certificate_check_interval = Duration::from_secs(1);
        assert!(next.needs_restart(&s).is_empty());
        let flag = load(&Args {
            certificate_check_interval: Some(Duration::from_secs(2)),
            ..with_file(path)
        })
        .unwrap();
        assert_eq!(flag.certificate_check_interval, Duration::from_secs(2));
        let default = load(&Args {
            upstream: Some("a:1".into()),
            ..Args::default()
        })
        .unwrap();
        assert_eq!(default.certificate_check_interval, Duration::from_secs(60));
    }

    #[test]
    fn reads_the_trusted_proxies() {
        let path = file(
            "trusted.toml",
            "version = 1\n[listen]\ntrusted_proxies = [\"10.0.0.0/8\", \"2001:db8::1\"]\nproxy_protocol = true\n[[upstream]]\naddress = \"a:1\"\n",
        );
        let s = load(&with_file(path.clone())).unwrap();
        assert_eq!(
            s.client_addresses,
            ClientAddresses {
                trusted_proxies: vec!["10.0.0.0/8".parse().unwrap(), "2001:db8::1".parse().unwrap()],
                proxy_protocol: true,
            }
        );
        assert!(
            s.to_toml()
                .contains("trusted_proxies = [\"10.0.0.0/8\", \"2001:db8::1/128\"]\nproxy_protocol = true\n"),
            "{}",
            s.to_toml()
        );
        // A reload applies them.
        let mut next = s.clone();
        next.client_addresses = ClientAddresses::default();
        assert!(next.needs_restart(&s).is_empty());
        // The flag takes the place of the file's list.
        let flags = load(&Args {
            trusted_proxies: Some(vec!["192.0.2.0/24".into()]),
            ..with_file(path)
        })
        .unwrap();
        assert_eq!(
            flags.client_addresses.trusted_proxies,
            ["192.0.2.0/24".parse().unwrap()]
        );

        let wrong = load(&Args {
            upstream: Some("a:1".into()),
            trusted_proxies: Some(vec!["10.0.0.0/40".into()]),
            ..Args::default()
        })
        .unwrap_err();
        assert_eq!(
            wrong,
            ["listen.trusted_proxies: 10.0.0.0/40: the prefix must be 0 to 32"]
        );
        let alone = load(&Args {
            upstream: Some("a:1".into()),
            proxy_protocol: true,
            ..Args::default()
        })
        .unwrap_err();
        assert_eq!(
            alone,
            ["listen.proxy_protocol needs listen.trusted_proxies: only the balancers named there send the header"]
        );
    }

    #[test]
    fn reads_the_limits() {
        let path = file(
            "limits.toml",
            "version = 1\n[[upstream]]\naddress = \"a:1\"\n[limits]\nconnections_per_role = 20\nhandshakes_per_second = 50\nconnections_per_address = 16\n",
        );
        let s = load(&Args {
            connections: Some(500),
            handshakes_per_second: Some(40),
            handshakes_per_second_per_address: Some(5),
            ..with_file(path.clone())
        })
        .unwrap();
        assert_eq!(
            s.limits,
            Limits {
                connections: Some(500),
                connections_per_address: Some(16),
                connections_per_role: Some(20),
                handshakes_per_second: Some(40),
                handshakes_per_second_per_address: Some(5),
            }
        );
        // A reload applies them, and --print-config shows them.
        let mut next = s.clone();
        next.limits.connections_per_role = None;
        assert!(next.needs_restart(&s).is_empty());
        assert!(
            s.to_toml()
                .contains("[limits]\nconnections = 500\nconnections_per_address = 16\nconnections_per_role = 20\nhandshakes_per_second = 40\nhandshakes_per_second_per_address = 5\n"),
            "{}",
            s.to_toml()
        );
        assert!(
            !load(&with_file(path))
                .unwrap()
                .to_toml()
                .contains("handshakes_per_second_per_address")
        );
        let default = load(&Args {
            upstream: Some("a:1".into()),
            ..Args::default()
        })
        .unwrap();
        // Open connections are capped unless told otherwise; the rest has no limit.
        assert_eq!(
            default.limits,
            Limits {
                connections: Some(DEFAULT_CONNECTIONS),
                connections_per_address: Some(DEFAULT_CONNECTIONS_PER_ADDRESS),
                ..Limits::default()
            }
        );
        assert!(
            default
                .to_toml()
                .contains("[limits]\nconnections = 10000\nconnections_per_address = 256\n"),
            "{}",
            default.to_toml()
        );

        let zero = load(&with_file(file(
            "zero.toml",
            "version = 1\n[[upstream]]\naddress = \"a:1\"\n[limits]\nhandshakes_per_second = 0\nx = 1\n",
        )))
        .unwrap_err();
        assert!(zero[0].contains("unknown field `x`"), "{zero:?}");
        let zero = load(&with_file(file(
            "zero.toml",
            "version = 1\n[[upstream]]\naddress = \"a:1\"\n[limits]\nhandshakes_per_second = 0\n",
        )))
        .unwrap_err();
        assert!(
            zero[0].starts_with("limits.handshakes_per_second in ")
                && zero[0].ends_with(": 0 refuses everything; leave it out for no limit"),
            "{zero:?}"
        );
        assert!(Args::try_parse_from(["postgrejs-gateway", "--connections-per-role", "0"]).is_err());
    }

    #[test]
    fn checks_the_rest_of_the_settings() {
        let args = |f: fn(&mut Args)| {
            let mut a = Args {
                upstream: Some("db:1".into()),
                ..Args::default()
            };
            f(&mut a);
            load(&a).unwrap_err().join("\n")
        };
        assert!(args(|a| a.upstream = None).contains("no upstream"));
        assert!(args(|a| a.token_renewal = Some(Duration::from_secs(600))).contains("renewal must be shorter"));
        assert!(args(|a| a.tls_cert = Some("cert.pem".into())).contains("needs its key"));
        assert!(args(|a| a.state_url = Some("postgres://h:x/db".into())).contains("state URL"));
        let path = file(
            "dup.toml",
            "version = 1\n[[upstream]]\ndatabase = \"a\"\naddress = \"a:1\"\n[[upstream]]\ndatabase = \"a\"\naddress = \"b:1\"\n",
        );
        assert!(load(&with_file(path)).unwrap_err()[0].contains("more than one upstream for database a"));
        let path = file(
            "both.toml",
            "version = 1\n[[upstream]]\naddress = \"a:1\"\nmonitor_url = \"postgres://a\"\nmonitor_url_file = \"/x\"\n",
        );
        assert!(load(&with_file(path)).unwrap_err()[0].contains("not both"));
        let path = file(
            "gone.toml",
            "version = 1\n[[upstream]]\naddress = \"a:1\"\nmonitor_url_file = \"/nowhere\"\n",
        );
        assert!(load(&with_file(path)).unwrap_err()[0].contains("cannot read /nowhere"));
        let path = file(
            "tls.toml",
            "version = 1\n[[upstream]]\naddress = \"a:1\"\n[listen.tls]\ncert = \"/nowhere\"\nkey = \"/nowhere\"\n",
        );
        assert!(load(&with_file(path)).unwrap_err()[0].starts_with("TLS: "));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_password_others_can_read() {
        let text = "version = 1\n[[upstream]]\naddress = \"a:1\"\nmonitor_url = \"postgres://m:s3cret@a/db\"\n";
        let path = file("open.toml", text);
        assert!(load(&with_file(path.clone())).is_ok());
        chmod(&path, 0o644);
        let errors = load(&with_file(path)).unwrap_err();
        assert!(errors[0].contains("other users can read it"), "{errors:?}");
        // Without a password in it the file may be read by anyone.
        let path = file("open-no-password.toml", &text.replace("m:s3cret@", "m@"));
        chmod(&path, 0o644);
        assert!(load(&with_file(path)).is_ok());
    }

    #[test]
    fn tells_what_needs_a_restart() {
        let base = load(&Args {
            upstream: Some("db:1".into()),
            ..Args::default()
        })
        .unwrap();
        let mut next = base.clone();
        next.allow_origins = vec!["https://a.test".into()];
        next.monitor_interval = Duration::from_secs(5);
        next.log_level = Level::Debug;
        assert!(next.needs_restart(&base).is_empty());
        next.listen = "0.0.0.0:1".into();
        next.upstreams[0].address = "db:2".into();
        next.session_idle = Duration::from_secs(5);
        next.state_url = Some("postgres://s@x/y".into());
        next.log_format = Format::Json;
        next.tls = Some(TlsFiles {
            cert: "c".into(),
            key: "k".into(),
        });
        assert_eq!(
            next.needs_restart(&base),
            [
                "listen.address",
                "listen.tls",
                "upstream",
                "sessions",
                "state",
                "log.format"
            ]
        );
    }

    #[test]
    fn reads_the_agents_listener() {
        let key = postgrejs_gateway_protocol::keys::generate();
        let keys = file("keys", &postgrejs_gateway_protocol::keys::file_line(&key, &["shop"]));
        let path = file(
            "agents.toml",
            &format!(
                "version = 1\n[agents]\nlisten = \"0.0.0.0:9443\"\nregistration_keys_file = \"{}\"\n",
                keys.display()
            ),
        );
        // No upstream is needed when agents may connect.
        let s = load(&with_file(path.clone())).unwrap();
        let agents = s.agents.clone().unwrap();
        assert_eq!(agents.listen, "0.0.0.0:9443");
        assert_eq!(agents.registration_keys_file, keys);
        assert!(agents.tls.is_none() && s.upstreams.is_empty());
        let printed = s.to_toml();
        assert!(printed.contains("[agents]\nlisten = \"0.0.0.0:9443\""), "{printed}");
        assert_eq!(load(&with_file(file("agents-printed.toml", &printed))).unwrap(), s);

        let args = Args {
            agents_listen: Some("127.0.0.1:0".into()),
            ..with_file(path)
        };
        let moved = load(&args).unwrap();
        assert_eq!(moved.needs_restart(&s), ["agents.listen"]);
        assert_eq!(read_keys(&keys).unwrap().len(), 1);

        let path = file(
            "advertised.toml",
            &format!(
                "version = 1\n[state]\nurl = \"postgres://state@db/gateway\"\n\
                 [agents]\nlisten = \"0.0.0.0:9443\"\nadvertise = \"10.0.1.7:9443\"\n\
                 registration_keys_file = \"{}\"\n",
                keys.display()
            ),
        );
        let advertised = load(&with_file(path.clone())).unwrap();
        assert_eq!(
            advertised.agents.as_ref().unwrap().advertise.as_deref(),
            Some("10.0.1.7:9443")
        );
        let printed = advertised.to_toml();
        assert!(printed.contains("advertise = \"10.0.1.7:9443\""), "{printed}");
        assert_eq!(
            load(&with_file(file("advertised-printed.toml", &printed))).unwrap(),
            advertised
        );
        let flag = load(&Args {
            agents_advertise: Some("[fd00::7]:9443".into()),
            ..with_file(path)
        })
        .unwrap();
        assert_eq!(flag.needs_restart(&advertised), ["agents.advertise"]);
    }

    #[test]
    fn reads_the_identity_providers() {
        let base = "version = 1\n[[upstream]]\naddress = \"db:5432\"\n";
        let block = |issuer: &str, extra: &str| {
            format!(
                "[[access.oidc]]\nissuer = \"{issuer}\"\naudience = \"postgrejs\"\n\
                 roles = [\"shop_*\"]\ndatabases = [\"shop\"]\n{extra}"
            )
        };
        let text = format!(
            "{base}{}{}",
            block("https://login.example.com/realms/shop", "role_claim = \"pg_role\"\n"),
            block("https://auth.example.com/", "")
        );
        let settings = load(&with_file(file("oidc.toml", &text))).unwrap();
        assert_eq!(settings.oidc.len(), 2);
        assert_eq!(settings.oidc[0].role_claim, "pg_role");
        assert_eq!(settings.oidc[1].role_claim, "sub");
        assert_eq!(settings.oidc[1].databases, Some(vec!["shop".to_string()]));
        let printed = settings.to_toml();
        assert!(printed.contains("[[access.oidc]]"), "{printed}");
        assert!(!printed.contains("tokens_file"), "{printed}");
        assert_eq!(load(&with_file(file("oidc-printed.toml", &printed))).unwrap(), settings);
        let plain = load(&with_file(file("oidc-plain.toml", base))).unwrap();
        assert_eq!(settings.needs_restart(&plain), ["access.oidc"]);

        // Plain HTTP only on this machine, for tests.
        let local = format!("{base}{}", block("http://127.0.0.1:8080/realms/shop", ""));
        assert!(load(&with_file(file("oidc-local.toml", &local))).is_ok());

        let errors = |name: &str, text: String| load(&with_file(file(name, &text))).unwrap_err().join("\n");
        let insecure = errors(
            "oidc-http.toml",
            format!("{base}{}", block("http://login.example.com", "")),
        );
        assert!(
            insecure.contains("access.oidc[0].issuer") && insecure.contains("is not https://"),
            "{insecure}"
        );
        let twice = errors(
            "oidc-twice.toml",
            format!(
                "{base}{}{}",
                block("https://a.example.com", ""),
                block("https://a.example.com", "")
            ),
        );
        assert!(
            twice.contains("access.oidc[1].issuer") && twice.contains("earlier block"),
            "{twice}"
        );
        let bad = errors(
            "oidc-bad.toml",
            format!(
                "{base}[[access.oidc]]\nissuer = \"https://a.example.com\"\naudience = \"\"\n\
                 roles = []\ndatabases = [\"*\", \"shop\"]\nca_file = \"/nonexistent/ca.pem\"\n"
            ),
        );
        for field in ["audience", "roles", "databases", "ca_file"] {
            assert!(bad.contains(&format!("access.oidc[0].{field}")), "{field}: {bad}");
        }
        let all = format!(
            "{base}[[access.oidc]]\nissuer = \"https://a.example.com\"\naudience = \"x\"\n\
             roles = [\"*\"]\ndatabases = [\"*\"]\n"
        );
        assert_eq!(
            load(&with_file(file("oidc-all.toml", &all))).unwrap().oidc[0].databases,
            None
        );
    }

    #[test]
    fn reads_allow_passwordless_without_an_agents_listener() {
        let plain = file("plain.toml", "version = 1\n[[upstream]]\naddress = \"db:5432\"\n");
        let refused = load(&with_file(plain.clone())).unwrap();
        assert!(!refused.allow_passwordless);
        assert!(!refused.to_toml().contains("[agents]"));

        // It applies to the upstreams as well, so it needs no listener.
        let path = file(
            "passwordless.toml",
            "version = 1\n[[upstream]]\naddress = \"db:5432\"\n[agents]\nallow_passwordless = true\n",
        );
        let allowed = load(&with_file(path)).unwrap();
        assert!(allowed.allow_passwordless && allowed.agents.is_none());
        let printed = allowed.to_toml();
        assert!(printed.contains("[agents]\nallow_passwordless = true"), "{printed}");
        assert_eq!(
            load(&with_file(file("passwordless-printed.toml", &printed))).unwrap(),
            allowed
        );
        assert_eq!(allowed.needs_restart(&refused), ["agents.allow_passwordless"]);

        let flag = load(&Args {
            allow_passwordless: true,
            ..with_file(plain)
        })
        .unwrap();
        assert_eq!(flag, allowed);
    }

    #[test]
    fn checks_the_agents_listener() {
        let errors = |args: Args| load(&args).unwrap_err().join("\n");
        let keys = file("bad-keys", "not-a-hash shop\n");
        assert!(
            errors(Args {
                agents_listen: Some("127.0.0.1:0".into()),
                ..Args::default()
            })
            .contains("needs a registration key file")
        );
        assert!(
            errors(Args {
                registration_keys_file: Some(keys.clone()),
                upstream: Some("db:1".into()),
                ..Args::default()
            })
            .contains("there is no agents' listener")
        );
        let bad = errors(Args {
            agents_listen: Some("127.0.0.1:0".into()),
            registration_keys_file: Some(keys.clone()),
            ..Args::default()
        });
        assert!(
            bad.contains(&format!("{}: line 1: not-a-hash", keys.display())),
            "{bad}"
        );
        assert!(
            errors(Args {
                agents_tls_cert: Some("c".into()),
                upstream: Some("db:1".into()),
                ..Args::default()
            })
            .contains("needs its key")
        );

        let good = file("good-keys", "");
        let advertising = |address: &str, state: Option<&str>| {
            errors(Args {
                agents_listen: Some("127.0.0.1:0".into()),
                registration_keys_file: Some(good.clone()),
                agents_advertise: Some(address.into()),
                state_url: state.map(str::to_string),
                ..Args::default()
            })
        };
        assert_eq!(
            advertising("10.0.1.7:9443", None),
            "agents.advertise needs a state database (--state-url): the proxies find each other there"
        );
        let state = Some("postgres://state@db/gateway");
        assert_eq!(
            advertising("10.0.1.7", state),
            "agents.advertise: 10.0.1.7 is not host:port, such as 10.0.1.7:9443"
        );
        assert_eq!(advertising(":9443", state), "agents.advertise: :9443 names no host");
        assert_eq!(
            advertising("fd00::7:9443", state),
            "agents.advertise: fd00::7:9443: write an IPv6 address in brackets, such as [fd00::7]:9443"
        );
        assert_eq!(
            advertising("10.0.1.7:0", state),
            "agents.advertise: 10.0.1.7:0 is not host:port: 0 is not a port"
        );
        assert!(
            errors(Args {
                agents_advertise: Some("10.0.1.7:9443".into()),
                upstream: Some("db:1".into()),
                ..Args::default()
            })
            .contains("agents.advertise is set, but there is no agents' listener")
        );
    }

    #[test]
    fn checks_the_certificates_for_postgresql() {
        let pem = rcgen::generate_simple_self_signed(vec!["db".into()])
            .unwrap()
            .cert
            .pem();
        let ca = file("pg-ca.pem", &pem);
        let with = |state: &PathBuf, monitor: &PathBuf| Args {
            upstream: Some("db:5432".into()),
            state_url: Some("postgres://s@state/gateway".into()),
            state_ca_file: Some(state.clone()),
            monitor_url: Some("postgres://m@db/app".into()),
            monitor_ca_file: Some(monitor.clone()),
            ..Args::default()
        };
        let s = load(&with(&ca, &ca)).unwrap();
        assert_eq!(
            (s.state_ca_file.as_ref(), s.monitor_ca_file.as_ref()),
            (Some(&ca), Some(&ca))
        );
        let printed = s.to_toml();
        assert_eq!(
            printed.matches(&format!("ca_file = \"{}\"", ca.display())).count(),
            2,
            "{printed}"
        );
        let mut changed = s.clone();
        changed.state_ca_file = None;
        changed.monitor_ca_file = None;
        assert_eq!(changed.needs_restart(&s), ["state", "monitor.ca_file"]);

        let nowhere = PathBuf::from("/nowhere.pem");
        let errors = load(&with(&nowhere, &nowhere)).unwrap_err();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors[0].starts_with("state.ca_file: cannot read certificates from /nowhere.pem"),
            "{errors:?}"
        );
        assert!(
            errors[1].starts_with("monitor.ca_file: cannot read certificates from /nowhere.pem"),
            "{errors:?}"
        );

        // From the file, where every upstream's monitor shares one ca_file, named once when wrong.
        let config = file(
            "pg-ca.toml",
            "version = 1\n[[upstream]]\ndatabase = \"a\"\naddress = \"db:1\"\nmonitor_url = \"postgres://m@db/a\"\n\
             [[upstream]]\ndatabase = \"b\"\naddress = \"db:2\"\nmonitor_url = \"postgres://m@db/b\"\n\
             [monitor]\nca_file = \"/nowhere.pem\"\n",
        );
        let errors = load(&Args {
            config: Some(config.clone()),
            ..Args::default()
        })
        .unwrap_err();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].starts_with(&format!("monitor.ca_file in {}: cannot read", config.display())),
            "{errors:?}"
        );
    }
}
